//! Plans: what the builder does with the JSON values at a position of type
//! `T`, compiled once per type.
//!
//! A plan is the cast of [`crate::expr::cast::cast`] specialized to the
//! values JSON can have (null, bool, int64, float64, string, records whose
//! fields are in input order, and arrays whose element type is the union of
//! their elements' types).  Plans refer to each other by index, so a
//! recursive named type is a cycle of plans.  The builders (see
//! [`super::build`]) are made from plans as values arrive, one per position
//! in the data.

// Types are hash keys here as elsewhere in the runtime: a type's hash and
// equality depend only on its immutable identity.
#![allow(clippy::mutable_key_type)]

use std::collections::HashMap;

use superdb::Type;
use superdb_vector::types::{TypeView, view};

use crate::expr::cast::{UnionChoice, admits_null, union_choice};

/// A plan's index in [`Plans`].
pub(super) type PlanId = u32;

/// The kinds of JSON scalars, which index a leaf's columns.
pub(super) const K_NULL: usize = 0;
pub(super) const K_BOOL: usize = 1;
pub(super) const K_INT: usize = 2;
pub(super) const K_FLOAT: usize = 3;
pub(super) const K_STRING: usize = 4;
pub(super) const SCALARS: usize = 5;

/// The type of a JSON scalar of each kind.
pub(super) const KIND_TYPES: [Type; SCALARS] = [
    Type::NULL,
    Type::BOOL,
    Type::INT64,
    Type::FLOAT64,
    Type::STRING,
];

/// What a position of a type does with a value.
pub(super) enum Plan {
    /// A type that isn't a container: scalars are kept as read and cast
    /// with [`crate::expr::cast::cast`] when the batch is done, unless
    /// `ident` says the kind's type is the type (so the cast is the
    /// identity).  `null_bad` says a null can't be cast to the type (a
    /// null cast to `T` is a null of `T|null`, which isn't `T`).
    Leaf {
        typ: Type,
        ident: [bool; SCALARS],
        null_bad: bool,
    },
    /// A named type whose underlying type is a container (or a union or
    /// option): the value cast to the inner type, named.  The cast takes a
    /// null to a named type `N` to a null of `N|null` (see
    /// `ComplexCaster::cast_one`), even if `N` admits null, so a null here
    /// isn't a value of `N`.
    Named { typ: Type, inner: PlanId },
    /// A record type: each field's value is cast to its type, a field the
    /// value doesn't have is a none if its type is an option (else the
    /// cast is an error), and other fields are dropped.
    Record {
        typ: Type,
        fields: Vec<PlanId>,
        /// Each field's name, and its index by name.
        names: Vec<Box<[u8]>>,
        lut: HashMap<Box<[u8]>, u32>,
        /// Whether each field's type is an option (or a named one), so
        /// that an absent field is a none.
        optional: Vec<bool>,
    },
    /// An array or (`set`) set type.
    Array { typ: Type, elem: PlanId, set: bool },
    /// A map type: an object's keys are the map's keys and its values the
    /// map's values (the cast of a record to a map).  Only a map whose key
    /// type is a string type takes objects.
    Map {
        typ: Type,
        key: PlanId,
        val: PlanId,
        string_keys: bool,
    },
    /// An option type: the value cast to the inner type is a some, and a
    /// null is a none if the inner type doesn't admit null.
    Option {
        typ: Type,
        inner: PlanId,
        null_is_none: bool,
    },
    /// A union type: the value goes in the member the cast picks.
    Union {
        typ: Type,
        members: Vec<PlanId>,
        /// The member each kind of scalar goes in (`None` if the cast
        /// tries each member value by value, which the builder leaves to
        /// the cast).
        scalars: [Option<u32>; SCALARS],
        /// The member any record or array goes in, if the choice doesn't
        /// depend on its type; otherwise the builder looks at the type.
        container: Option<u32>,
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

/// The plans of a type and the types below it.
pub(super) struct Plans {
    pub plans: Vec<Plan>,
    memo: HashMap<Type, PlanId>,
}

/// The member of the union `union` a value of type `from` goes in, as the
/// cast picks it (`None` if the builder leaves the value to the slow path:
/// the cast tries each member value by value, or see below).
pub(super) fn member_for(from: &Type, union: &Type) -> Option<u32> {
    match union_choice(from, union) {
        UnionChoice::Member(t) | UnionChoice::Cast(t) => Some(t as u32),
        UnionChoice::Singleton(t) => {
            // In a union of one type and null, a value cast to a member
            // whose underlying type is a union loses the member: the cast
            // splits its result by union member (APPLY_RIP_UNIONS), which
            // goes through the member's name, and a split piece's type is
            // no member of the union, so it's left out of it (e.g., 82 cast
            // to t0|null where t0 is uint8|null is 82::uint8).  The slow
            // path gives what the cast does.
            let TypeView::Union(members) = view(union) else {
                unreachable!("not a union")
            };
            (!matches!(view(members[t].under()), TypeView::Union(_))).then_some(t as u32)
        }
        UnionChoice::Fit => None,
    }
}

impl Plans {
    /// The plans of `typ`, whose plan is the first.
    pub(super) fn new(typ: &Type) -> Plans {
        let mut p = Plans {
            plans: Vec::new(),
            memo: HashMap::new(),
        };
        p.plan(typ);
        p
    }

    pub(super) fn get(&self, id: PlanId) -> &Plan {
        &self.plans[id as usize]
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
            ident: [false; SCALARS],
            null_bad: true,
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
                let lut = names
                    .iter()
                    .enumerate()
                    .map(|(i, n)| (n.clone(), i as u32))
                    .collect();
                let optional = fields.iter().map(|f| f.ty.is_option_type()).collect();
                let plans = fields.iter().map(|f| self.plan(&f.ty)).collect();
                Plan::Record {
                    typ,
                    fields: plans,
                    names,
                    lut,
                    optional,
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
                let mut scalars = KIND_TYPES.map(|k| member_for(&k, &typ));
                // The cast takes a null to the union with null added (see
                // `ComplexCaster::cast_one`), which is the union only if
                // null is a member, and then the null is that member.
                scalars[K_NULL] = members
                    .iter()
                    .position(|m| *m == Type::NULL)
                    .map(|t| t as u32);
                let container = fixed_container_member(&members);
                let plans = members.iter().map(|m| self.plan(m)).collect();
                Plan::Union {
                    typ,
                    members: plans,
                    scalars,
                    container,
                }
            }
            _ => {
                let ident = KIND_TYPES.map(|k| k == typ);
                Plan::Leaf {
                    null_bad: *typ.under() != Type::NULL,
                    ident,
                    typ,
                }
            }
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

/// The member of a union of `members` that the cast picks for any record
/// or array, if that doesn't depend on its type: in a union of one type
/// and null or missing (`T|null`), it's `T` unless `T` is a union, since
/// the value isn't null or missing and can be a member of no other union.
fn fixed_container_member(members: &[Type]) -> Option<u32> {
    if members.len() != 2 {
        return None;
    }
    let nullish = |t: &Type| *t == Type::NULL || *t == Type::MISSING;
    let (tag, inner) = if nullish(&members[0]) {
        (1, &members[1])
    } else if nullish(&members[1]) {
        (0, &members[0])
    } else {
        return None;
    };
    (!matches!(view(inner.under()), TypeView::Union(_))).then_some(tag)
}
