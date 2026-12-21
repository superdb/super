//! Plans: the positions of a type `T`, compiled once, and which JSON
//! values fit each of them.
//!
//! A plan is a position in `T`: a record, array, map, option, union or
//! named type, or a leaf (any other type).  Plans refer to each other by
//! index, so a recursive named type is a cycle of plans.  The matcher (see
//! [`super::matcher`]) runs over plans, and the builders (see
//! [`super::build`]) are made from them.
//!
//! # Which JSON values fit which types
//!
//! A JSON value *fits* a position if the reader puts it there as it is
//! (casting a scalar to the position's type, see below).  These rules
//! define the reader, and the ambiguity check of [`super::check`] is
//! exact for them.  A value that fits nowhere is cast by the slow path,
//! so its value (or error) is the cast's either way.
//!
//! Scalars fit by the kind of their JSON literal, and kinds don't cross:
//!
//! | JSON literal | fits |
//! |---|---|
//! | `null` | the type `null`; an option's none (if its type doesn't admit null, else what null fits in the option's type); in a union, only a member that is `null` itself |
//! | `true`, `false` | `bool` |
//! | an integer (no `.` or exponent) | `int8` to `int64`, `uint8` to `uint64`, if in range |
//! | any other number | `float16`, `float32`, `float64`, if the cast succeeds |
//! | a string | `string`, `bytes`, `timestamp`, `duration`, `ip`, `net`, `uuid` and enums, if the cast succeeds |
//!
//! An object fits a record type if its keys are fields, each field the type
//! requires (whose type isn't an option) is there, and each value fits its
//! field's type.  An object fits a map type whose key type is `string` if
//! each value fits the map's value type.  An array fits an array or set
//! type if each element fits its element type.  A value fits a union if it
//! fits a member, an option if it fits the option's type (and null as
//! above), and a named type if it fits the underlying type, except null:
//! the cast takes null to a named type `N` to a null of `N|null`.  Nothing
//! fits other types (`all`, `type`, errors and the like).

// Types are hash keys here as elsewhere in the runtime: a type's hash and
// equality depend only on its immutable identity.
#![allow(clippy::mutable_key_type)]

use std::collections::HashMap;

use superdb::Type;
use superdb_vector::types::{TypeView, view};

use crate::expr::cast::admits_null;

/// A plan's index in [`Plans`].
pub(super) type PlanId = u32;

/// No plan, field or state.
pub(super) const NONE: u32 = u32::MAX;

/// The kinds of parser events that a value starts with: the kinds of JSON
/// scalars, objects and arrays.
pub(super) const E_NULL: u8 = 0;
pub(super) const E_BOOL: u8 = 1;
pub(super) const E_INT: u8 = 2;
pub(super) const E_FLOAT: u8 = 3;
pub(super) const E_STR: u8 = 4;
pub(super) const E_OBJ: u8 = 5;
pub(super) const E_ARR: u8 = 6;
pub(super) const EVENTS: usize = 7;

/// The type of a JSON scalar of each kind, its natural type.
pub(super) const KIND_TYPES: [Type; 5] = [
    Type::NULL,
    Type::BOOL,
    Type::INT64,
    Type::FLOAT64,
    Type::STRING,
];

/// What a position of a type is.
pub(super) enum Plan {
    /// A type that isn't a container: the scalars of `kind` (if any kind
    /// fits it) are kept as read and cast with
    /// [`crate::expr::cast::cast`] when the batch is done, unless `ident`
    /// (the kind's type is the type, so the cast is the identity).
    Leaf {
        typ: Type,
        kind: Option<u8>,
        ident: bool,
    },
    /// A named type whose underlying type is a container (or a union or
    /// option).
    Named { typ: Type, inner: PlanId },
    /// A record type.
    Record {
        typ: Type,
        fields: Vec<PlanId>,
        /// Each field's name and key symbol (see [`Plans::sym`]).
        names: Vec<Box<[u8]>>,
        /// Each field's index by symbol.
        by_sym: HashMap<u32, u32>,
        /// Whether each field's type is an option (or a named one), so
        /// that an absent field is a none, and how many aren't.
        optional: Vec<bool>,
        required: u16,
    },
    /// An array or (`set`) set type.
    Array { typ: Type, elem: PlanId, set: bool },
    /// A map type: an object's keys are the map's keys and its values the
    /// map's values (the cast of a record to a map).  Only a map whose key
    /// type is `string` takes objects.
    Map {
        typ: Type,
        key: PlanId,
        val: PlanId,
        string_keys: bool,
    },
    /// An option type: a value that fits the inner type is a some, and a
    /// null is a none if the inner type doesn't admit null.
    Option {
        typ: Type,
        inner: PlanId,
        null_is_none: bool,
    },
    /// A union type.
    Union {
        typ: Type,
        members: Vec<PlanId>,
        /// The member that is `null` itself, where a null goes.
        null_member: Option<u32>,
        /// The members nothing goes in (see [`closed_members`]).
        closed: Vec<bool>,
    },
}

impl Plan {
    pub(super) fn typ(&self) -> &Type {
        match self {
            Plan::Leaf { typ, .. }
            | Plan::Named { typ, .. }
            | Plan::Record { typ, .. }
            | Plan::Array { typ, .. }
            | Plan::Map { typ, .. }
            | Plan::Option { typ, .. }
            | Plan::Union { typ, .. } => typ,
        }
    }
}

/// The plans of a type and the types below it, and the symbols of their
/// records' field names.
pub(super) struct Plans {
    pub plans: Vec<Plan>,
    memo: HashMap<Type, PlanId>,
    /// The symbol of each field name, and each symbol's name.
    syms: HashMap<Box<[u8]>, u32>,
    pub names: Vec<Box<[u8]>>,
}

const INTS: [Type; 8] = [
    Type::INT8,
    Type::INT16,
    Type::INT32,
    Type::INT64,
    Type::UINT8,
    Type::UINT16,
    Type::UINT32,
    Type::UINT64,
];
const FLOATS: [Type; 3] = [Type::FLOAT16, Type::FLOAT32, Type::FLOAT64];
const STRINGS: [Type; 7] = [
    Type::STRING,
    Type::BYTES,
    Type::TIMESTAMP,
    Type::DURATION,
    Type::IP,
    Type::NET,
    Type::UUID,
];

/// The kind of JSON scalar that fits values of `typ`, a leaf type, if any.
pub(super) fn leaf_kind(typ: &Type) -> Option<u8> {
    if *typ == Type::NULL {
        return Some(E_NULL);
    }
    let u = typ.under();
    if let TypeView::Enum(_) = view(u) {
        return Some(E_STR);
    }
    if *u == Type::BOOL {
        Some(E_BOOL)
    } else if INTS.contains(u) {
        Some(E_INT)
    } else if FLOATS.contains(u) {
        Some(E_FLOAT)
    } else if STRINGS.contains(u) {
        Some(E_STR)
    } else {
        None
    }
}

impl Plans {
    /// The plans of `typ`, whose plan is the first.
    pub(super) fn new(typ: &Type) -> Plans {
        let mut p = Plans {
            plans: Vec::new(),
            memo: HashMap::new(),
            syms: HashMap::new(),
            names: Vec::new(),
        };
        p.plan(typ);
        p
    }

    #[inline]
    pub(super) fn get(&self, id: PlanId) -> &Plan {
        &self.plans[id as usize]
    }

    /// The symbol of the key `raw` (the bytes of a JSON key, unescaped), or
    /// [`NONE`] if no record has a field of that name.  Keys are compared
    /// after their conversion to strings (invalid UTF-8 becomes U+FFFD), as
    /// the JSON reader compares them.
    pub(super) fn sym(&self, raw: &[u8]) -> u32 {
        let found = if std::str::from_utf8(raw).is_ok() {
            self.syms.get(raw)
        } else {
            let s = superdb_sio::jsonio::to_string(raw);
            self.syms.get(s.as_bytes())
        };
        found.copied().unwrap_or(NONE)
    }

    fn intern(&mut self, name: &[u8]) -> u32 {
        if let Some(&s) = self.syms.get(name) {
            return s;
        }
        let s = self.names.len() as u32;
        self.names.push(name.into());
        self.syms.insert(name.into(), s);
        s
    }

    fn plan(&mut self, typ: &Type) -> PlanId {
        if let Some(&id) = self.memo.get(typ) {
            return id;
        }
        // The plan's slot is taken before the plans below it are made, so a
        // recursive type refers to it.
        let id = self.plans.len() as PlanId;
        self.plans.push(Plan::Leaf {
            typ: typ.clone(),
            kind: None,
            ident: false,
        });
        self.memo.insert(typ.clone(), id);
        let plan = superdb_vector::stack::grow(|| self.make(typ));
        self.plans[id as usize] = plan;
        id
    }

    fn make(&mut self, typ: &Type) -> Plan {
        let typ = typ.clone();
        match view(&typ) {
            TypeView::Named(_, inner) if is_container(inner.under()) => {
                let inner = inner.clone();
                Plan::Named {
                    inner: self.plan(&inner),
                    typ,
                }
            }
            TypeView::Record(fields) => {
                let fields = fields.to_vec();
                let names: Vec<Box<[u8]>> =
                    fields.iter().map(|f| f.name.as_bytes().into()).collect();
                let by_sym = names
                    .iter()
                    .enumerate()
                    .map(|(i, n)| (self.intern(n), i as u32))
                    .collect();
                let optional: Vec<bool> = fields.iter().map(|f| f.ty.is_option_type()).collect();
                let required = optional.iter().filter(|o| !**o).count() as u16;
                let plans = fields.iter().map(|f| self.plan(&f.ty)).collect();
                Plan::Record {
                    typ,
                    fields: plans,
                    names,
                    by_sym,
                    optional,
                    required,
                }
            }
            TypeView::Array(inner) | TypeView::Set(inner) => {
                let inner = inner.clone();
                Plan::Array {
                    set: matches!(typ, Type::Set(_)),
                    elem: self.plan(&inner),
                    typ,
                }
            }
            TypeView::Map(k, v) => {
                let (k, v) = (k.clone(), v.clone());
                Plan::Map {
                    string_keys: *k.under() == Type::STRING,
                    key: self.plan(&k),
                    val: self.plan(&v),
                    typ,
                }
            }
            TypeView::Option(inner) => {
                let inner = inner.clone();
                Plan::Option {
                    null_is_none: !admits_null(&inner),
                    inner: self.plan(&inner),
                    typ,
                }
            }
            TypeView::Union(members) => {
                let members = members.to_vec();
                // The cast takes a null to the union with null added (see
                // `ComplexCaster::cast_one`), which is the union only if
                // null is a member, and then the null is that member.
                let null_member = members
                    .iter()
                    .position(|m| *m == Type::NULL)
                    .map(|t| t as u32);
                let closed = closed_members(&members);
                let plans = members.iter().map(|m| self.plan(m)).collect();
                Plan::Union {
                    typ,
                    members: plans,
                    null_member,
                    closed,
                }
            }
            _ => Plan::Leaf {
                kind: leaf_kind(&typ),
                ident: KIND_TYPES.contains(&typ),
                typ,
            },
        }
    }
}

/// True if values of `typ` (an underlying type) are built by a plan of
/// their own rather than cast as a leaf.
fn is_container(typ: &Type) -> bool {
    matches!(
        view(typ),
        TypeView::Record(_)
            | TypeView::Array(_)
            | TypeView::Set(_)
            | TypeView::Map(..)
            | TypeView::Option(_)
            | TypeView::Union(_)
    )
}

/// The members of a union of `members` that no value goes in.
///
/// In a union of one type `T` and null, the cast casts a value to `T`
/// and then splits the result by union member (APPLY_RIP_UNIONS), which
/// goes through `T`'s name if `T` is a named union, and a split piece's
/// type is no member of the union, so it's left out of it: 82 cast to
/// `t0|null`, where `t0` is `uint8|null`, is `82::uint8`.  The reader
/// leaves such values to the slow path, which gives what the cast does.
fn closed_members(members: &[Type]) -> Vec<bool> {
    let mut closed = vec![false; members.len()];
    if members.len() == 2 {
        for t in 0..2 {
            if members[1 - t] == Type::NULL
                && matches!(view(members[t].under()), TypeView::Union(_))
            {
                closed[t] = true;
            }
        }
    }
    closed
}
