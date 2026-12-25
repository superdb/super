//! Typedefs tables, which define complex types by type IDs local to the
//! table (e.g., the types of a BSUP frame or of a [`Context`]).
//!
//! Go source: the `TypeDefs`, `TypeDefsBuilder`, `TypeDefsEncoder`,
//! `TypeDefsMapper`, and `TypeIDMap` parts of `context.go` in the root
//! package.  (Go's `TypeDefsMerger` isn't ported yet; nothing here uses it.)

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::identity::{Claim, Def, Graph};
use crate::types::{Field, NamedType, Primitive, Type, FIRST_COMPLEX_ID};
use crate::typevalue::{TV_ARRAY, TV_ERROR, TV_OPTION, TV_SET, TV_SUPER};
use crate::varint::{put_name, put_uvarint, Cursor};

/// The code of a typedef (Go's `super.TypeDef...`).
pub const TYPEDEF_RECORD: u8 = 0;
/// The code of a typedef (Go's `super.TypeDef...`).
pub const TYPEDEF_ARRAY: u8 = 1;
/// The code of a typedef (Go's `super.TypeDef...`).
pub const TYPEDEF_SET: u8 = 2;
/// The code of a typedef (Go's `super.TypeDef...`).
pub const TYPEDEF_MAP: u8 = 3;
/// The code of a typedef (Go's `super.TypeDef...`).
pub const TYPEDEF_UNION: u8 = 4;
/// The code of a typedef (Go's `super.TypeDef...`).
pub const TYPEDEF_ENUM: u8 = 5;
/// The code of a typedef (Go's `super.TypeDef...`).
pub const TYPEDEF_ERROR: u8 = 6;
/// The code of a typedef (Go's `super.TypeDef...`).
pub const TYPEDEF_NAMED: u8 = 7;
/// The code of a typedef (Go's `super.TypeDef...`).
pub const TYPEDEF_SUPER: u8 = 8;
/// The code of a typedef (Go's `super.TypeDef...`).
pub const TYPEDEF_OPTION: u8 = 9;
/// The code of a typedef (Go's `super.TypeDef...`).
pub const TYPEDEF_DECIMAL: u8 = 10;
/// The code of a typedef (Go's `super.TypeDef...`).
pub const TYPEDEF_REF: u8 = 11;

/// The code of the typedef of a scope, which isn't a type.
pub const TYPEDEF_SCOPE: u8 = 12;
/// The code of the typedef of a named type in a scope.
pub const TYPEDEF_SCOPED_NAMED: u8 = 13;

/// Go's `MaxEnumSymbols`.
pub const MAX_ENUM_SYMBOLS: usize = 100_000;
/// Go's `MaxRecordFields`.
pub const MAX_RECORD_FIELDS: usize = 100_000;
/// Go's `MaxUnionTypes`.
pub const MAX_UNION_TYPES: usize = 100_000;

/// Bounds the nesting of the type of a value (or of a type value), as
/// writers ensure.  (Go has no bound.)  A value nested `MAX_DEPTH` deep, as
/// readers count it, can have a named, record, option and union type at
/// each level, as in `{a?:n1|string}` where `n1` is `{a?:n0|string}`.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) const MAX_TYPE_DEPTH: usize = 4 * crate::MAX_DEPTH + 4;
/// In a browser, whose stack is small (see [`crate::MAX_DEPTH`]), the
/// types of values and the types readers accept are bounded alike, at
/// about half the depth at which fusing a type overflows V8's stack in
/// Node (about 2,500), so a frame's fused type can't overflow it.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) const MAX_TYPE_DEPTH: usize = 3 * crate::MAX_DEPTH / 2 + 4;

/// Bounds the nesting of types in typedef tables and type values that
/// readers accept, so malformed input can't take unbounded stack.  The
/// fused types in the headers of frames and super frames can be deeper
/// than the types of values (e.g., the union of a chain of named types
/// `MAX_TYPE_DEPTH` deep and another type): fusing adds at most a union for each level of
/// the types fused, and merging adds at most a super type for each level of
/// that, so the fused type of types nested `MAX_TYPE_DEPTH` deep is nested
/// at most `4 * MAX_TYPE_DEPTH + 2` deep.  (Go writes such headers too.)
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub const MAX_FUSED_TYPE_DEPTH: usize = 4 * MAX_TYPE_DEPTH + 4;
/// See [`MAX_TYPE_DEPTH`].
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub const MAX_FUSED_TYPE_DEPTH: usize = MAX_TYPE_DEPTH;

/// Go's `unboundID`: the inner type ID of a named type declared but not yet
/// bound.
const UNBOUND_ID: u32 = 0xdead_beef;

/// A read-only table of type definitions (typedefs) whose type IDs are local
/// to the table, where the ID of the kth typedef is
/// [`FIRST_COMPLEX_ID`]` + k` and a typedef refers to other types by their
/// IDs (Go's `TypeDefs`).
///
/// A table is serialized (see [`TypeDefs::bytes`]) as the number of
/// typedefs followed by two sections: the offset of each typedef in the
/// second section, in type ID order, and the encoding of each typedef.  The
/// number and the offsets are uvarints.
#[derive(Clone, Debug)]
pub struct TypeDefs {
    /// `offsets[k]` is the offset of the typedef with ID
    /// `FIRST_COMPLEX_ID + k`, and the last offset is the end of the last
    /// typedef.
    offsets: Vec<u32>,
    bytes: Vec<u8>,
}

impl Default for TypeDefs {
    fn default() -> Self {
        TypeDefs {
            offsets: vec![0],
            bytes: Vec::new(),
        }
    }
}

impl TypeDefs {
    /// Go's `NewTypeDefsFromBytes`: the table serialized in `bytes`, or
    /// `None` if the serialization is malformed.  It checks the offsets but
    /// not the typedefs, so a malformed typedef is found only when it's
    /// looked up.  Empty bytes is an empty table.
    pub fn from_bytes(bytes: &[u8]) -> Option<TypeDefs> {
        if bytes.is_empty() {
            return Some(TypeDefs::default());
        }
        let mut c = Cursor::new(bytes);
        let n = c.uvarint().ok()?;
        // Each offset takes at least one byte.
        if n > c.buf.len() as u64 {
            return None;
        }
        let n = n as usize;
        let mut offsets = Vec::with_capacity(n + 1);
        for i in 0..n {
            let off = c.uvarint().ok()?;
            if off > u64::from(u32::MAX) {
                return None;
            }
            let off = off as u32;
            // The first typedef starts the section and each typedef takes at
            // least one byte.
            if (i == 0 && off != 0) || (i > 0 && off <= offsets[i - 1]) {
                return None;
            }
            offsets.push(off);
        }
        let section = c.buf;
        if section.len() as u64 > u64::from(u32::MAX)
            || (n > 0 && section.len() as u32 <= offsets[n - 1])
        {
            return None;
        }
        offsets.push(section.len() as u32);
        Some(TypeDefs {
            offsets,
            bytes: section.to_vec(),
        })
    }

    /// Go's `TypeDefs.Bytes`: the serialization of the table, which is
    /// empty for an empty table.
    pub fn bytes(&self) -> Vec<u8> {
        let n = self.n_types();
        let mut out = Vec::new();
        if n == 0 {
            return out;
        }
        put_uvarint(&mut out, n as u64);
        for &off in &self.offsets[..n] {
            put_uvarint(&mut out, u64::from(off));
        }
        out.extend_from_slice(&self.bytes[..self.offsets[n] as usize]);
        out
    }

    /// Go's `Serialization`: the encoding of the typedef with ID `id`, or
    /// `None` if there isn't one.
    pub fn serialization(&self, id: u32) -> Option<&[u8]> {
        if id < FIRST_COMPLEX_ID || (id - FIRST_COMPLEX_ID) as usize >= self.n_types() {
            return None;
        }
        let slot = (id - FIRST_COMPLEX_ID) as usize;
        Some(&self.bytes[self.offsets[slot] as usize..self.offsets[slot + 1] as usize])
    }

    /// Returns the number of typedefs in the table.
    pub fn n_types(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// Go's `namedInner`: the inner type ID of the named type with ID `id`,
    /// which is [`UNBOUND_ID`] if it isn't bound yet.
    fn named_inner(&self, id: u32) -> u32 {
        let b = self.serialization(id).expect("named typedef");
        assert_eq!(b[0], TYPEDEF_NAMED);
        let mut c = Cursor::new(&b[1..]);
        c.name().expect("named typedef");
        decode_fixed_id(c.buf).expect("named typedef").0
    }

    /// Go's `conncomps`: the named types of the connected components of a
    /// possibly mutually recursive type, or `None` if the table is
    /// malformed or nested more than `MAX_FUSED_TYPE_DEPTH` deep (which
    /// sets `too_deep`).  `acyclic` holds the IDs of types that earlier walks of
    /// the table found reach no loop, which aren't walked again; if the
    /// type with ID `id` reaches none, the IDs this walk reached are added.
    fn conncomps(
        &self,
        id: u32,
        acyclic: &mut HashSet<u32>,
        too_deep: &mut bool,
    ) -> Option<Vec<CompId>> {
        let mut w = Walk {
            scoreboard: HashMap::new(),
            done: HashSet::new(),
            acyclic,
            too_deep: false,
        };
        if !self.loops(id, &mut w, 0) {
            *too_deep |= w.too_deep;
            return None;
        }
        let comps: Vec<CompId> = w
            .scoreboard
            .into_iter()
            .filter(|(_, c)| c.count > 1)
            .map(|(name, c)| CompId {
                name,
                inner: c.inner,
            })
            .collect();
        if comps.is_empty() {
            acyclic.extend(w.done);
        }
        Some(comps)
    }

    /// Go's `loops`: updates the walk's scoreboard with the named types
    /// reachable from `id` and returns false if the table is malformed.
    /// Each type but a named type must refer only to types that precede
    /// it, so a malformed table can't cause unbounded recursion.  (Rust
    /// also bounds the depth, since a chain of named types can still
    /// recurse deeply.)
    ///
    /// Each type is walked once, so the walk takes time linear in the size
    /// of the table: Go walks a type again each time it's reached, which
    /// takes time exponential in the depth of a type whose parts are
    /// shared (e.g., `{a:t,b:t}` where `t` is `{a:u,b:u}`, and so on).  A
    /// type reached again after its walk is done isn't walked, so a named
    /// type is counted again only if it's reached while its own inner type
    /// is being walked: a loop (which goes through a type being walked)
    /// still counts, but a named type reached twice through shared parts
    /// doesn't (Go counts it).
    fn loops(&self, id: u32, w: &mut Walk, depth: usize) -> bool {
        crate::stack::grow(|| {
            if id < FIRST_COMPLEX_ID {
                return true;
            }
            if depth > MAX_FUSED_TYPE_DEPTH {
                w.too_deep = true;
                return false;
            }
            if w.done.contains(&id) || w.acyclic.contains(&id) {
                return true;
            }
            let Some(b) = self.serialization(id) else {
                return false;
            };
            let mut c = Cursor::new(&b[1..]);
            let child = |c: &mut Cursor, w: &mut Walk| -> bool {
                match c.uvarint_u32() {
                    Ok(cid) => cid < id && self.loops(cid, w, depth + 1),
                    Err(_) => false,
                }
            };
            let ok = match b[0] {
                TYPEDEF_NAMED => {
                    let Ok(name) = c.name() else {
                        return false;
                    };
                    let Some((inner, _)) = decode_fixed_id(c.buf) else {
                        return false;
                    };
                    if let Some(comp) = w.scoreboard.get_mut(&name) {
                        if comp.inner != inner {
                            return false;
                        }
                        comp.count += 1;
                        return true;
                    }
                    w.scoreboard.insert(name, Comp { inner, count: 1 });
                    self.loops(inner, w, depth + 1)
                }
                TYPEDEF_RECORD => {
                    let Ok(n) = c.len() else {
                        return false;
                    };
                    if n > MAX_RECORD_FIELDS {
                        return false;
                    }
                    (0..n).all(|_| c.name().is_ok() && child(&mut c, w))
                }
                TYPEDEF_ARRAY | TYPEDEF_SET | TYPEDEF_ERROR | TYPEDEF_SUPER | TYPEDEF_OPTION => {
                    child(&mut c, w)
                }
                TYPEDEF_REF => c.bytes(16).is_ok() && child(&mut c, w),
                TYPEDEF_MAP => child(&mut c, w) && child(&mut c, w),
                TYPEDEF_UNION => {
                    let Ok(n) = c.len() else {
                        return false;
                    };
                    if n > MAX_UNION_TYPES {
                        return false;
                    }
                    (0..n).all(|_| child(&mut c, w))
                }
                TYPEDEF_ENUM | TYPEDEF_DECIMAL => true,
                _ => false,
            };
            if ok {
                w.done.insert(id);
            }
            ok
        })
    }
}

/// The state of a walk of [`TypeDefs::loops`].
struct Walk<'a> {
    scoreboard: HashMap<String, Comp>,
    /// The IDs of the types walked.
    done: HashSet<u32>,
    /// The IDs of types earlier walks found reach no loop.
    acyclic: &'a HashSet<u32>,
    /// Whether the walk went too deep.
    too_deep: bool,
}

struct Comp {
    inner: u32,
    count: usize,
}

pub(crate) struct CompId {
    pub(crate) name: String,
    pub(crate) inner: u32,
}

pub(crate) fn put_fixed_id(b: &mut [u8], id: u32) {
    b[..4].copy_from_slice(&id.to_be_bytes());
}

pub(crate) fn decode_fixed_id(b: &[u8]) -> Option<(u32, &[u8])> {
    if b.len() < 4 {
        return None;
    }
    Some((u32::from_be_bytes([b[0], b[1], b[2], b[3]]), &b[4..]))
}

/// Builds a [`TypeDefs`] from type IDs, interning each typedef by its
/// encoding so there is one typedef for every type (Go's
/// `TypeDefsBuilder`).
#[derive(Clone, Debug, Default)]
pub struct TypeDefsBuilder {
    defs: TypeDefs,
    lut: HashMap<Vec<u8>, u32>,
}

impl TypeDefsBuilder {
    /// Returns an empty builder.
    pub fn new() -> TypeDefsBuilder {
        TypeDefsBuilder::default()
    }

    /// Empties the builder.
    pub fn reset(&mut self) {
        self.defs.bytes.clear();
        self.defs.offsets.truncate(1);
        self.lut.clear();
    }

    /// Returns the table built so far.
    pub fn type_defs(&self) -> &TypeDefs {
        &self.defs
    }

    /// Go's `Snapshot`: a copy of the table built so far.  (Go shares the
    /// builder's storage.)
    pub fn snapshot(&self) -> TypeDefs {
        self.defs.clone()
    }

    /// Returns the serialization of the table built so far.
    pub fn bytes(&self) -> Vec<u8> {
        self.defs.bytes()
    }

    /// Returns the table built, without copying it as
    /// [`TypeDefsBuilder::snapshot`] does.
    pub fn into_type_defs(self) -> TypeDefs {
        self.defs
    }

    /// Returns the number of typedefs in the table.
    pub fn n_types(&self) -> usize {
        self.defs.n_types()
    }

    /// Removes the typedefs after the first `n`, as if they'd never been
    /// entered.
    pub(crate) fn truncate(&mut self, n: usize) {
        if n >= self.n_types() {
            return;
        }
        let end = FIRST_COMPLEX_ID + n as u32;
        self.lut.retain(|_, id| *id < end);
        self.defs.bytes.truncate(self.defs.offsets[n] as usize);
        self.defs.offsets.truncate(n + 1);
    }

    fn append_in_place(&mut self) -> u32 {
        let slot = (self.defs.offsets.len() - 1) as u32;
        self.defs.offsets.push(self.defs.bytes.len() as u32);
        slot + FIRST_COMPLEX_ID
    }

    /// Go's `Lookup`: the ID of the typedef at `at` through the end of the
    /// table's bytes, which is entered if it's new and otherwise removed.
    pub(crate) fn lookup(&mut self, at: usize) -> u32 {
        let mut key = &self.defs.bytes[at..];
        // A named typedef is keyed on its name alone, not its inner type
        // ID, so it's found whether or not it's bound yet (to support
        // recursive types).  One in a scope is keyed on its scope, name and
        // identity, not its label or inner type ID.
        match key[0] {
            TYPEDEF_NAMED => key = &key[..key.len() - 4],
            TYPEDEF_SCOPED_NAMED => key = &key[..key.len() - 8],
            _ => {}
        }
        if let Some(&id) = self.lut.get(key) {
            self.defs.bytes.truncate(at);
            return id;
        }
        let key = key.to_vec();
        let id = self.append_in_place();
        self.lut.insert(key, id);
        id
    }

    /// Go's `begin`: starts a typedef with code `typedef` at the end of the
    /// bytes and returns its position for [`TypeDefsBuilder::lookup`].
    pub(crate) fn begin(&mut self, typedef: u8) -> usize {
        let at = self.defs.bytes.len();
        self.defs.bytes.push(typedef);
        at
    }

    pub(crate) fn append_bytes(&mut self, b: &[u8]) {
        self.defs.bytes.extend_from_slice(b);
    }

    pub(crate) fn append_uvarint(&mut self, v: u64) {
        put_uvarint(&mut self.defs.bytes, v);
    }

    pub(crate) fn append_name(&mut self, name: &str) {
        put_name(&mut self.defs.bytes, name);
    }

    /// Go's `BindTypeRecord`.
    pub fn bind_type_record(&mut self, names: &[&str], ids: &[u32]) -> u32 {
        let at = self.begin(TYPEDEF_RECORD);
        self.append_uvarint(ids.len() as u64);
        for (name, &id) in names.iter().zip(ids) {
            self.append_name(name);
            self.append_uvarint(u64::from(id));
        }
        self.lookup(at)
    }

    /// Go's `BindTypeWrapped`: the ID of the array, set, error, super, or
    /// option type (`typedef`) whose inner type has ID `inner`.
    pub fn bind_type_wrapped(&mut self, typedef: u8, inner: u32) -> u32 {
        let at = self.begin(typedef);
        self.append_uvarint(u64::from(inner));
        self.lookup(at)
    }

    /// Go's `BindTypeMap`.
    pub fn bind_type_map(&mut self, key: u32, val: u32) -> u32 {
        let at = self.begin(TYPEDEF_MAP);
        self.append_uvarint(u64::from(key));
        self.append_uvarint(u64::from(val));
        self.lookup(at)
    }

    /// Go's `BindTypeUnion`: the ID of the union whose members have IDs
    /// `ids`, in the members' canonical order.
    pub fn bind_type_union(&mut self, ids: &[u32]) -> u32 {
        let at = self.begin(TYPEDEF_UNION);
        self.append_uvarint(ids.len() as u64);
        for &id in ids {
            self.append_uvarint(u64::from(id));
        }
        self.lookup(at)
    }

    /// Go's `BindTypeEnum`.
    pub fn bind_type_enum(&mut self, symbols: &[String]) -> u32 {
        let at = self.begin(TYPEDEF_ENUM);
        self.append_uvarint(symbols.len() as u64);
        for s in symbols {
            self.append_name(s);
        }
        self.lookup(at)
    }

    /// Go's `BindTypeDecimal`.
    pub fn bind_type_decimal(&mut self, precision: u32, scale: u32) -> u32 {
        let at = self.begin(TYPEDEF_DECIMAL);
        self.append_uvarint(u64::from(precision));
        self.append_uvarint(u64::from(scale));
        self.lookup(at)
    }

    /// Go's `BindTypeRef`: the ID of the ref type for the table with ID
    /// `table` whose key type has ID `key`.
    pub fn bind_type_ref(&mut self, table: &[u8; 16], key: u32) -> u32 {
        let at = self.begin(TYPEDEF_REF);
        self.append_bytes(table);
        self.append_uvarint(u64::from(key));
        self.lookup(at)
    }

    /// Go's `checkBinding`: fails if the named type with ID `id` is bound to
    /// a type other than the one with ID `inner`.
    fn check_binding(&self, name: &str, id: u32, inner: u32) -> Result<()> {
        let bound = self.defs.named_inner(id);
        if bound != UNBOUND_ID && bound != inner {
            return Err(Error::Redefined(name.to_string()));
        }
        Ok(())
    }

    /// Go's `LookupName`: the ID of the named type with `name`.
    pub fn lookup_name(&self, name: &str) -> Option<u32> {
        let mut key = vec![TYPEDEF_NAMED];
        put_name(&mut key, name);
        self.lut.get(&key).copied()
    }

    /// Go's `DeclareTypeNamed`: enters the named type with `name` and
    /// returns its ID and the position of its inner type's ID, which
    /// [`TypeDefsBuilder::bind_type_named`] sets (so the inner type may
    /// refer to the named type).  It returns `None` if `name` is already
    /// declared.
    pub fn declare_type_named(&mut self, name: &str) -> Option<(u32, usize)> {
        let at = self.begin(TYPEDEF_NAMED);
        self.append_name(name);
        if self.lut.contains_key(&self.defs.bytes[at..]) {
            self.defs.bytes.truncate(at);
            return None;
        }
        let patch = self.defs.bytes.len();
        self.defs.bytes.extend_from_slice(&UNBOUND_ID.to_be_bytes());
        Some((self.lookup(at), patch))
    }

    /// Returns the ID of the entry for `scope`.
    pub(crate) fn bind_scope(&mut self, scope: &str) -> u32 {
        let at = self.begin(TYPEDEF_SCOPE);
        self.append_name(scope);
        self.lookup(at)
    }

    /// Like [`TypeDefsBuilder::declare_type_named`], for a type in the scope
    /// whose entry has ID `scope`.  If the type is already declared, it
    /// returns its ID and no position.
    pub(crate) fn declare_type_scoped(
        &mut self,
        scope: u32,
        name: &str,
        identity: &[u8; 16],
    ) -> (u32, Option<usize>) {
        let at = self.begin(TYPEDEF_SCOPED_NAMED);
        self.append_uvarint(u64::from(scope));
        self.append_name(name);
        self.append_bytes(identity);
        self.append_bytes(&[0; 4]);
        let patch = self.defs.bytes.len();
        self.append_bytes(&UNBOUND_ID.to_be_bytes());
        let n = self.n_types();
        let id = self.lookup(at);
        (id, (self.n_types() > n).then_some(patch))
    }

    /// Gives `label` to the type in a scope with ID `id`: its entry gets the
    /// label if it has none, and otherwise an entry with the label is added
    /// for the same type, whose ID this returns.
    pub(crate) fn add_label(&mut self, id: u32, label: u32) -> Option<u32> {
        let slot = (id - FIRST_COMPLEX_ID) as usize;
        let end = self.defs.offsets[slot + 1] as usize;
        let at = end - 8..end - 4;
        if self.defs.bytes[at.clone()] == [0; 4] {
            self.defs.bytes[at].copy_from_slice(&label.to_be_bytes());
            return None;
        }
        let begin = self.defs.offsets[slot] as usize;
        self.defs.bytes.extend_from_within(begin..end);
        let end = self.defs.bytes.len();
        self.defs.bytes[end - 8..end - 4].copy_from_slice(&label.to_be_bytes());
        Some(self.append_in_place())
    }

    /// Forgets that the type in a scope with ID `id` is declared, as
    /// [`TypeDefsBuilder::forget_name`] does for a global type.
    pub(crate) fn forget_scoped(&mut self, id: u32) {
        if let Some(b) = self.defs.serialization(id) {
            self.lut.remove(&b[..b.len() - 8]);
        }
    }

    /// Forgets that `name` is declared, so declaring it again enters a new
    /// named typedef.  (Its typedef stays in the table.)
    pub(crate) fn forget_name(&mut self, name: &str) {
        let mut key = vec![TYPEDEF_NAMED];
        put_name(&mut key, name);
        self.lut.remove(&key);
    }

    /// Go's `BindTypeNamed`: sets the inner type ID of the named type
    /// declared with `patch`.
    pub fn bind_type_named(&mut self, patch: usize, inner: u32) {
        put_fixed_id(&mut self.defs.bytes[patch..patch + 4], inner);
    }
}

/// Encodes types from contexts into a [`TypeDefsBuilder`], entering each
/// type and the types it refers to and remembering the ID of each type it
/// encodes (Go's `TypeDefsEncoder`).
#[derive(Default)]
pub struct TypeDefsEncoder {
    builder: TypeDefsBuilder,
    /// The ID in the table of each type encoded, by its context's serial
    /// number and its ID in its context.  (Go keys on the type's pointer.)
    to_id: HashMap<(u64, u32), u32>,
    /// The depth of each type in the table, by its ID: one more than the
    /// deepest type it refers to (a primitive type's is zero, as is that
    /// of a named type that refers to itself).
    depths: HashMap<u32, usize>,
    /// The keys entered in `to_id` by the current lookup, which are
    /// removed if it fails.
    log: Vec<(u64, u32)>,
    /// How deep the current lookup is in the type it looks up.
    level: usize,
    /// The types in scopes in the table, with their IDs, from each context
    /// they came from.
    scoped: Vec<(u32, Arc<NamedType>)>,
}

/// The error for a type nested more than [`MAX_FUSED_TYPE_DEPTH`] deep.
fn too_deep() -> Error {
    Error::msg(format!("type nested more than {MAX_FUSED_TYPE_DEPTH} deep"))
}

/// Whether `e` is [`TypeDefsEncoder`]'s error for a type nested too deeply.
pub(crate) fn is_too_deep(e: &Error) -> bool {
    e.to_string() == too_deep().to_string()
}

impl TypeDefsEncoder {
    /// Returns an empty encoder.
    pub fn new() -> TypeDefsEncoder {
        TypeDefsEncoder::default()
    }

    /// Empties the encoder.
    pub fn reset(&mut self) {
        self.builder.reset();
        self.to_id.clear();
        self.depths.clear();
        self.log.clear();
        self.scoped.clear();
    }

    /// Returns the table built so far, without the labels of types.
    pub fn builder(&self) -> &TypeDefsBuilder {
        &self.builder
    }

    /// Returns the serialization of the table built so far, with the labels
    /// its types have by now.
    pub fn bytes(&self) -> Vec<u8> {
        let mut labels = BTreeSet::new();
        for (id, named) in &self.scoped {
            labels.extend(named.labels().into_iter().map(|label| (*id, label)));
        }
        if labels.is_empty() {
            return self.builder.bytes();
        }
        let mut b = self.builder.clone();
        for (id, label) in labels {
            b.add_label(id, label);
        }
        b.bytes()
    }

    /// Go's `TypeDefsEncoder.LookupType`: the ID of `ty` in the table,
    /// entering it if needed.  It fails if a name is bound to two types
    /// (Go panics), or if the type is nested more than
    /// [`MAX_FUSED_TYPE_DEPTH`] deep, which a reader would reject.  If it fails, the table and the
    /// encoder are as they were.
    pub fn lookup_type(&mut self, ty: &Type) -> Result<u32> {
        let n = self.builder.n_types();
        self.log.clear();
        let res = self.lookup(ty);
        if res.is_err() {
            for key in self.log.drain(..) {
                self.to_id.remove(&key);
            }
            self.builder.truncate(n);
            let end = FIRST_COMPLEX_ID + n as u32;
            self.depths.retain(|id, _| *id < end);
            self.scoped.retain(|(id, _)| *id < end);
        }
        self.log.clear();
        res
    }

    /// Returns the depth of the type with ID `id` in the table: zero for a
    /// primitive type, and one more than the deepest type it refers to for
    /// any other (except a named type that refers to itself).
    pub(crate) fn depth(&self, id: u32) -> usize {
        self.depths.get(&id).copied().unwrap_or(0)
    }

    /// Remembers that the type keyed by `key` has ID `id`.
    fn remember(&mut self, key: (u64, u32), id: u32) {
        self.to_id.insert(key, id);
        self.log.push(key);
    }

    /// Enters the types in scopes that have labels among those `ty`, a type
    /// value, refers to, since the type value doesn't have the labels.
    pub fn enter_labels(&mut self, ty: &Type) -> Result<()> {
        let mut seen = HashSet::new();
        let mut todo = Vec::new();
        crate::identity::named_refs(ty, &mut seen, &mut todo);
        while let Some(named) = todo.pop() {
            crate::identity::named_refs(named.inner(), &mut seen, &mut todo);
            if !named.labels().is_empty() {
                self.lookup_type(&Type::Named(named))?;
            }
        }
        Ok(())
    }

    /// Like [`TypeDefsEncoder::lookup_type`], but for a type that's too deep
    /// (see [`is_too_deep`]) it enters `any`, which every type fits: a
    /// frame's fused type, which is only a summary of its values' types.
    pub fn lookup_fused_type(&mut self, ty: &Type) -> Result<u32> {
        match self.lookup_type(ty) {
            Err(e) if is_too_deep(&e) => self.lookup_type(&Type::ANY),
            res => res,
        }
    }

    /// Fails before descending more than [`MAX_FUSED_TYPE_DEPTH`] levels
    /// into a type, so a type too deep to enter can't overflow the stack
    /// (in a browser, where it can't grow).
    fn lookup(&mut self, ty: &Type) -> Result<u32> {
        // A type at this level is nested this deep in the type looked up
        // (a primitive type at the bottom doesn't count).
        if self.level > MAX_FUSED_TYPE_DEPTH {
            return Err(too_deep());
        }
        self.level += 1;
        let res = self.lookup1(ty);
        self.level -= 1;
        res
    }

    fn lookup1(&mut self, ty: &Type) -> Result<u32> {
        crate::stack::grow(|| {
            let ctx = match ty.ctx() {
                None => return Ok(ty.type_id()),
                Some(ctx) => ctx,
            };
            let key = (ctx, ty.type_id());
            if let Some(&id) = self.to_id.get(&key) {
                return Ok(id);
            }
            let id = match ty {
                Type::Primitive(_) => unreachable!(),
                Type::Record(fields) => {
                    let mut ids = Vec::with_capacity(fields.len());
                    for f in fields.iter() {
                        ids.push(self.lookup(&f.ty)?);
                    }
                    let depth = self.check_depth(&ids)?;
                    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
                    let id = self.builder.bind_type_record(&names, &ids);
                    self.depths.insert(id, depth);
                    id
                }
                Type::Array(t) => self.wrapped(TYPEDEF_ARRAY, t)?,
                Type::Set(t) => self.wrapped(TYPEDEF_SET, t)?,
                Type::Error(t) => self.wrapped(TYPEDEF_ERROR, t)?,
                Type::Super(t) => self.wrapped(TYPEDEF_SUPER, t)?,
                Type::Option(t) => self.wrapped(TYPEDEF_OPTION, t)?,
                Type::Map(kv) => {
                    let k = self.lookup(&kv.0)?;
                    let v = self.lookup(&kv.1)?;
                    let depth = self.check_depth(&[k, v])?;
                    let id = self.builder.bind_type_map(k, v);
                    self.depths.insert(id, depth);
                    id
                }
                Type::Union(types) => {
                    // The members of an interned union are in canonical order.
                    let mut ids = Vec::with_capacity(types.len());
                    for t in types.iter() {
                        ids.push(self.lookup(t)?);
                    }
                    let depth = self.check_depth(&ids)?;
                    let id = self.builder.bind_type_union(&ids);
                    self.depths.insert(id, depth);
                    id
                }
                Type::Enum(symbols) => self.builder.bind_type_enum(symbols),
                Type::Decimal(d) => self.builder.bind_type_decimal(d.0, d.1),
                Type::Ref(r) => {
                    let k = self.lookup(&r.1)?;
                    let depth = self.check_depth(&[k])?;
                    let id = self.builder.bind_type_ref(&r.0, k);
                    self.depths.insert(id, depth);
                    id
                }
                Type::Named(named) => return self.lookup_type_named(key, named),
            };
            self.remember(key, id);
            Ok(id)
        })
    }

    fn wrapped(&mut self, typedef: u8, inner: &Type) -> Result<u32> {
        let inner = self.lookup(inner)?;
        let depth = self.check_depth(&[inner])?;
        let id = self.builder.bind_type_wrapped(typedef, inner);
        self.depths.insert(id, depth);
        Ok(id)
    }

    /// The depth of a type that refers to the types `ids`, which fails if
    /// it's more than a reader allows.
    fn check_depth(&self, ids: &[u32]) -> Result<usize> {
        let depth = 1 + ids
            .iter()
            .map(|id| self.depths.get(id).copied().unwrap_or(0))
            .max()
            .unwrap_or(0);
        if depth > MAX_FUSED_TYPE_DEPTH {
            return Err(too_deep());
        }
        Ok(depth)
    }

    fn lookup_type_named(&mut self, key: (u64, u32), named: &Arc<NamedType>) -> Result<u32> {
        if !named.scope().is_empty() {
            return self.lookup_type_scoped(key, named);
        }
        // Remember the ID before encoding the inner type, which may refer to
        // the named type.
        if let Some(id) = self.builder.lookup_name(named.name()) {
            // The name is already bound (e.g., by a type from another
            // context), so it must be bound to the same type here.
            self.remember(key, id);
            let inner = self.lookup(named.inner())?;
            self.builder.check_binding(named.name(), id, inner)?;
            return Ok(id);
        }
        let (id, patch) = self
            .builder
            .declare_type_named(named.name())
            .expect("name isn't declared");
        self.remember(key, id);
        let inner = self.lookup(named.inner())?;
        let depth = self.check_depth(&[inner])?;
        self.builder.bind_type_named(patch, inner);
        self.depths.insert(id, depth);
        Ok(id)
    }

    fn lookup_type_scoped(&mut self, key: (u64, u32), named: &Arc<NamedType>) -> Result<u32> {
        let scope = self.builder.bind_scope(named.scope());
        let identity = named.identity().expect("identity");
        let (id, patch) = self
            .builder
            .declare_type_scoped(scope, named.name(), identity);
        self.remember(key, id);
        self.scoped.push((id, named.clone()));
        if let Some(patch) = patch {
            let inner = self.lookup(named.inner())?;
            let depth = self.check_depth(&[inner])?;
            self.builder.bind_type_named(patch, inner);
            self.depths.insert(id, depth);
        }
        Ok(id)
    }
}

/// A named type a [`TypeDefsMapper`] has declared in its context and will
/// bind (Go's `patch`).  Its [`NamedPatch`](crate::context::NamedPatch)
/// is held by the call frame that binds it.
struct Patch {
    named: Arc<NamedType>,
    inner: u32,
}

/// The labels of types in scopes, by [`ScopedDef::key`].
type Labels = HashMap<Vec<u8>, Vec<u32>>;

/// Creates the types of a [`TypeDefs`] table in a [`Context`] as their IDs
/// are looked up, caching each (Go's `TypeDefsMapper`).
pub struct TypeDefsMapper {
    defs: Arc<TypeDefs>,
    sctx: Context,
    cache: HashMap<u32, Option<Type>>,
    patches: HashMap<String, Patch>,
    depth: usize,
    /// A name the table binds to a type other than the context's, if a
    /// lookup failed for that reason (for errors; Go has none).
    redefined: Option<String>,
    /// Whether a lookup failed for a type nested too deeply.
    too_deep: bool,
    /// The IDs of types found to reach no loop of named types (see
    /// [`TypeDefs::conncomps`]), so that a chain of named types is walked
    /// once rather than once for each name.
    acyclic: HashSet<u32>,
    /// The labels of the types in scopes, by the part of their typedefs
    /// before the label, if the table has scopes.
    labels: Option<Labels>,
    /// Why a lookup in a table with scopes failed.
    failed: Option<String>,
}

/// The typedef of a named type in a scope.
struct ScopedDef<'a> {
    scope: u32,
    name: String,
    identity: [u8; 16],
    label: u32,
    inner: u32,
    /// The typedef without its label and inner type ID.
    key: &'a [u8],
}

impl TypeDefs {
    fn scoped(&self, id: u32) -> Option<ScopedDef<'_>> {
        let b = self.serialization(id)?;
        let mut c = Cursor::new(b.strip_prefix(&[TYPEDEF_SCOPED_NAMED])?);
        let scope = c.uvarint_u32().ok().filter(|&s| s < id)?;
        let name = c.name().ok()?;
        let identity = c.bytes(16).ok()?.try_into().ok()?;
        let (label, rest) = decode_fixed_id(c.buf)?;
        let (inner, rest) = decode_fixed_id(rest)?;
        rest.is_empty().then_some(ScopedDef {
            scope,
            name,
            identity,
            label,
            inner,
            key: &b[..b.len() - 8],
        })
    }

    fn scope(&self, id: u32) -> Option<String> {
        let b = self.serialization(id)?;
        let mut c = Cursor::new(b.strip_prefix(&[TYPEDEF_SCOPE])?);
        c.name().ok().filter(|s| !s.is_empty() && c.is_empty())
    }

    /// The labels of the types in scopes, by [`ScopedDef::key`], or `None`
    /// if the table has no scopes.
    fn labels(&self) -> Option<std::result::Result<Labels, String>> {
        let ids = FIRST_COMPLEX_ID..FIRST_COMPLEX_ID + self.n_types() as u32;
        let code = |id: u32| self.bytes[self.offsets[(id - FIRST_COMPLEX_ID) as usize] as usize];
        if !ids.clone().any(|id| code(id) == TYPEDEF_SCOPE) {
            return None;
        }
        let mut scopes = HashSet::new();
        let mut labels: Labels = HashMap::new();
        for id in ids {
            match code(id) {
                TYPEDEF_SCOPE => {
                    if !self.scope(id).is_some_and(|s| scopes.insert(s)) {
                        return Some(Err(format!("bad scope at type ID {id}")));
                    }
                }
                TYPEDEF_SCOPED_NAMED => {
                    let Some(def) = self.scoped(id) else {
                        return Some(Err(format!("bad typedef for ID {id}")));
                    };
                    labels.entry(def.key.to_vec()).or_default().push(def.label);
                }
                _ => {}
            }
        }
        for l in labels.values_mut() {
            l.sort_unstable();
            if l.windows(2).any(|w| w[0] == w[1]) || l.len() > 1 && l[0] == 0 {
                return Some(Err("typedefs table repeats a type".to_string()));
            }
        }
        Some(Ok(labels))
    }
}

impl TypeDefsMapper {
    /// Go's `NewTypeDefsMapper`.
    pub fn new(sctx: &Context, defs: Arc<TypeDefs>) -> TypeDefsMapper {
        let (labels, failed) = match defs.labels() {
            None => (None, None),
            Some(Ok(labels)) => (Some(labels), None),
            Some(Err(e)) => (Some(HashMap::new()), Some(e)),
        };
        TypeDefsMapper {
            defs,
            sctx: sctx.clone(),
            cache: HashMap::new(),
            patches: HashMap::new(),
            depth: 0,
            redefined: None,
            too_deep: false,
            acyclic: HashSet::new(),
            labels,
            failed,
        }
    }

    /// Returns why a lookup of type `id` failed.
    pub fn error(&self, id: u32) -> Error {
        if let Some(name) = &self.redefined {
            return Error::Redefined(name.clone());
        }
        if self.too_deep {
            return Error::malformed(format!("type nested more than {MAX_FUSED_TYPE_DEPTH} deep"));
        }
        match &self.failed {
            Some(msg) => Error::malformed(msg),
            None => Error::malformed(format!("bad type ID {id}")),
        }
    }

    /// Returns true if a lookup failed for a type nested more than
    /// [`MAX_FUSED_TYPE_DEPTH`] deep.
    pub fn too_deep(&self) -> bool {
        self.too_deep
    }

    /// Returns a name the table binds to a type other than the context's,
    /// if a lookup failed for that reason.
    pub fn redefined(&self) -> Option<&str> {
        self.redefined.as_deref()
    }

    /// Adds to the context the labels of all of the table's types, for types
    /// that occur only in type values, which have no labels.  An error is
    /// left to a lookup of a type that's used.
    pub fn add_labels(&mut self) {
        let Some(labels) = &self.labels else {
            return;
        };
        if self.failed.is_some() || labels.values().flatten().all(|&label| label == 0) {
            return;
        }
        let defs = self.defs.clone();
        for id in FIRST_COMPLEX_ID..FIRST_COMPLEX_ID + defs.n_types() as u32 {
            if defs.scoped(id).is_some_and(|def| def.label != 0) && self.lookup_type(id).is_none() {
                self.cache.clear();
                (self.failed, self.redefined, self.too_deep) = (None, None, false);
                return;
            }
        }
    }

    /// Returns the table the mapper maps.
    pub fn type_defs(&self) -> &Arc<TypeDefs> {
        &self.defs
    }

    /// Go's `TypeDefsMapper.LookupID`: the ID in the context of the type
    /// with ID `id` in the table, or `None` if it can't be mapped.
    pub fn lookup_id(&mut self, id: u32) -> Option<u32> {
        self.lookup_type(id).map(|t| t.type_id())
    }

    /// Go's `TypeDefsMapper.LookupType`: the type in the context of the
    /// type with ID `id` in the table, or `None` if the table is malformed
    /// or the type can't be created in the context (e.g., it binds a name
    /// the context binds to another type).
    pub fn lookup_type(&mut self, id: u32) -> Option<Type> {
        crate::stack::grow(|| {
            if let Some(t) = self.cache.get(&id) {
                return t.clone();
            }
            // Rust bounds the depth, since a chain of named types can recurse
            // deeply.
            if self.depth > MAX_FUSED_TYPE_DEPTH {
                self.too_deep = true;
                return None;
            }
            if self.labels.is_some() && id >= FIRST_COMPLEX_ID {
                let t = self.lookup_graph(id);
                self.cache.insert(id, t.clone());
                return t;
            }
            self.depth += 1;
            let t = self.lookup_type_uncached(id);
            self.depth -= 1;
            self.cache.insert(id, t.clone());
            t
        })
    }

    /// Looks up a type of a table with scopes, in which a named type can't
    /// be looked up by its name before its definition is known.
    fn lookup_graph(&mut self, id: u32) -> Option<Type> {
        if self.failed.is_some() {
            // Either the table is malformed, or a type it uses is.
            return None;
        }
        let mut b = GraphBuilder {
            graph: Graph::new(&self.sctx, false),
            nodes: HashMap::new(),
            named: HashMap::new(),
            m: self,
        };
        let types = b.node(id, 0).and_then(|_| {
            b.graph.finish()?;
            // The other types are complete too, so they needn't be built
            // again.
            let mut types = Vec::with_capacity(b.nodes.len());
            for (&id, &node) in &b.nodes {
                if let Some(t) = b.graph.finished(node) {
                    types.push((id, t.clone()));
                }
            }
            types.push((id, b.graph.resolve(b.nodes[&id])?));
            Ok(types)
        });
        match types {
            Ok(types) => {
                for (id, t) in types {
                    self.cache.insert(id, Some(t));
                }
                self.cache[&id].clone()
            }
            Err(Error::Redefined(name)) => {
                self.redefined.get_or_insert(name);
                None
            }
            Err(Error::Malformed(msg) | Error::Message(msg)) if !self.too_deep => {
                self.failed = Some(msg);
                None
            }
            Err(_) => None,
        }
    }

    fn child(&mut self, id: u32, cid: u32) -> Option<Type> {
        // A type but a named type must refer only to types that precede it
        // so a malformed table can't cause unbounded recursion.
        if cid >= id {
            return None;
        }
        self.lookup_type(cid)
    }

    fn lookup_type_uncached(&mut self, id: u32) -> Option<Type> {
        if id < FIRST_COMPLEX_ID {
            return Primitive::from_id(id).map(Type::Primitive);
        }
        let defs = self.defs.clone();
        let b = defs.serialization(id)?;
        let mut c = Cursor::new(&b[1..]);
        match b[0] {
            TYPEDEF_NAMED => self.lookup_named(id, &mut c),
            TYPEDEF_RECORD => {
                let n = c.len().ok()?;
                if n > MAX_RECORD_FIELDS {
                    return None;
                }
                let mut fields = Vec::with_capacity(n);
                for _ in 0..n {
                    let name = c.name().ok()?;
                    let cid = c.uvarint_u32().ok()?;
                    fields.push(Field::new(name, self.child(id, cid)?));
                }
                self.sctx.lookup_type_record(fields).ok()
            }
            TYPEDEF_ARRAY => {
                let inner = self.child(id, c.uvarint_u32().ok()?)?;
                Some(self.sctx.lookup_type_array(&inner))
            }
            TYPEDEF_SET => {
                let inner = self.child(id, c.uvarint_u32().ok()?)?;
                Some(self.sctx.lookup_type_set(&inner))
            }
            TYPEDEF_MAP => {
                let key = c.uvarint_u32().ok()?;
                let val = c.uvarint_u32().ok()?;
                let key = self.child(id, key)?;
                let val = self.child(id, val)?;
                Some(self.sctx.lookup_type_map(&key, &val))
            }
            TYPEDEF_UNION => {
                let n = c.len().ok()?;
                if n > MAX_UNION_TYPES {
                    return None;
                }
                let mut types = Vec::with_capacity(n);
                for _ in 0..n {
                    let cid = c.uvarint_u32().ok()?;
                    types.push(self.child(id, cid)?);
                }
                if crate::types::has_duplicates(&types) {
                    // A malformed table (Go makes the union, whose vectors
                    // then can't be built).
                    return None;
                }
                self.sctx.lookup_type_union(&types)
            }
            TYPEDEF_ENUM => {
                let n = c.len().ok()?;
                if n > MAX_ENUM_SYMBOLS {
                    return None;
                }
                let mut symbols = Vec::new();
                for _ in 0..n {
                    symbols.push(c.name().ok()?);
                }
                Some(self.sctx.lookup_type_enum(symbols))
            }
            TYPEDEF_DECIMAL => {
                let precision = c.uvarint().ok()?;
                let scale = c.uvarint().ok()?;
                crate::context::check_decimal(precision, scale).ok()?;
                Some(
                    self.sctx
                        .lookup_type_decimal(precision as u32, scale as u32),
                )
            }
            TYPEDEF_ERROR => {
                let inner = self.child(id, c.uvarint_u32().ok()?)?;
                Some(self.sctx.lookup_type_error(&inner))
            }
            TYPEDEF_REF => {
                let table: [u8; 16] = c.bytes(16).ok()?.try_into().ok()?;
                let key = self.child(id, c.uvarint_u32().ok()?)?;
                Some(self.sctx.lookup_type_ref(&table, &key))
            }
            TYPEDEF_SUPER => {
                let inner = self.child(id, c.uvarint_u32().ok()?)?;
                self.sctx.lookup_type_super(&inner).ok()
            }
            TYPEDEF_OPTION => {
                let inner = self.child(id, c.uvarint_u32().ok()?)?;
                if matches!(inner, Type::Option(_)) || inner == Type::MISSING || inner == Type::NONE
                {
                    return None;
                }
                Some(self.sctx.lookup_type_option(&inner))
            }
            // A malformed typedef.
            _ => None,
        }
    }

    fn lookup_named(&mut self, id: u32, c: &mut Cursor) -> Option<Type> {
        let name = c.name().ok()?;
        // Hold the binder while looking up and defining named types (see
        // Context).
        let sctx = self.sctx.clone();
        let _scope = sctx.binder_scope();
        // If a call frame up the stack is resolving a loop with this name,
        // it binds the type, so it's returned as is.
        if let Some(p) = self.patches.get(&name) {
            return Some(Type::Named(p.named.clone()));
        }
        let (inner_id, _) = decode_fixed_id(c.buf)?;
        if let Err(err) = crate::scope::check_type_name(&name) {
            self.failed = Some(err.to_string());
            return None;
        }
        if let Some(typ) = self.sctx.lookup_by_name(&name) {
            // The name is bound in the context, so it must be bound to the
            // inner type here.  Cache the named type first since the inner
            // type may refer to it.
            let Type::Named(named) = &typ else {
                unreachable!()
            };
            named.wait().ok()?;
            self.cache.insert(id, Some(typ.clone()));
            let ok = match self.lookup_type(inner_id) {
                Some(inner) => {
                    let ok = self.sctx.any_to_super(&inner) == *named.inner();
                    if !ok && self.redefined.is_none() {
                        self.redefined = Some(name.clone());
                    }
                    ok
                }
                None => false,
            };
            if !ok {
                self.cache.remove(&id);
                return None;
            }
            return Some(typ);
        }
        // The name isn't declared and isn't in a loop being resolved, so see
        // whether it starts a loop and otherwise just resolve it.
        let mut comps = self
            .defs
            .conncomps(id, &mut self.acyclic, &mut self.too_deep)?;
        if comps.is_empty() {
            let inner = self.lookup_type(inner_id)?;
            return match self.sctx.lookup_type_named(&name, &inner) {
                Ok(t) => Some(t),
                Err(err) => {
                    if matches!(err, Error::Redefined(_)) && self.redefined.is_none() {
                        self.redefined = Some(name);
                    }
                    None
                }
            };
        }
        // A name being resolved by a call frame up the stack is declared but
        // not yet bound.  That frame binds it, so it's left out here as
        // declare_block would wait for it to be bound.
        comps.retain(|cid| !self.patches.contains_key(&cid.name));
        let mark = sctx.declared_mark();
        let patches = match sctx.declare_block(&comps) {
            Ok(patches) => patches,
            Err(_) => {
                sctx.retract_from(mark);
                return None;
            }
        };
        let names: Vec<String> = patches
            .iter()
            .map(|(p, _)| p.named().name().to_string())
            .collect();
        let mut guards = Vec::new();
        for (p, inner) in patches {
            let named = p.named().clone();
            self.patches
                .insert(named.name().to_string(), Patch { named, inner });
            guards.push(p);
        }
        // With the patches pending, every named type of the loop resolves to
        // at least a placeholder.
        let inner = self.lookup_type(inner_id);
        let mut ok = inner.is_some();
        for (name, guard) in names.iter().zip(guards) {
            if !ok {
                // Dropping the rest of the guards forgets their names.
                break;
            }
            let pinner = self.patches.get(name).expect("patch").inner;
            ok = match self.lookup_type(pinner) {
                Some(pinner) => sctx.bind_type_named(guard, &pinner).is_ok(),
                None => false,
            };
        }
        // Go leaves the patches in place.  Remove them, since the types are
        // bound (or forgotten) and the context now has their names.
        for name in &names {
            self.patches.remove(name);
        }
        if !ok {
            // Forget the names of the loop (Go binds them to missing), and
            // the cached types that may refer to them.
            sctx.retract_from(mark);
            self.cache.clear();
            return None;
        }
        sctx.lookup_type_named(&name, &inner?).ok()
    }
}

/// Builds the types of a table with scopes.
struct GraphBuilder<'a> {
    m: &'a mut TypeDefsMapper,
    graph: Graph,
    /// The node of each type ID.
    nodes: HashMap<u32, usize>,
    /// The named type of the graph of each type ID of a named type.
    named: HashMap<u32, usize>,
}

impl GraphBuilder<'_> {
    fn node(&mut self, id: u32, depth: usize) -> Result<usize> {
        if let Some(&n) = self.nodes.get(&id) {
            return Ok(n);
        }
        if let Some(&d) = self.named.get(&id) {
            return Ok(self.graph.named(d));
        }
        let node = if let Some(p) = Primitive::from_id(id) {
            self.graph.typ(Type::Primitive(p))
        } else if let Some(Some(t)) = self.m.cache.get(&id) {
            self.graph.typ(t.clone())
        } else {
            if depth > MAX_FUSED_TYPE_DEPTH {
                self.m.too_deep = true;
                return Err(too_deep());
            }
            crate::stack::grow(|| self.new_node(id, depth + 1))?
        };
        self.nodes.insert(id, node);
        Ok(node)
    }

    fn new_node(&mut self, id: u32, depth: usize) -> Result<usize> {
        let bad = || Error::Malformed(format!("bad typedef for type ID {id}"));
        let defs = self.m.defs.clone();
        let b = defs.serialization(id).ok_or_else(bad)?;
        let mut c = Cursor::new(&b[1..]);
        // A type but a named type must refer only to types that precede it.
        let child = |c: &mut Cursor| c.uvarint_u32().ok().filter(|&c| c < id).ok_or_else(bad);
        match b[0] {
            TYPEDEF_NAMED => {
                let name = c.name()?;
                let (inner, _) = decode_fixed_id(c.buf).ok_or_else(bad)?;
                let def = Def {
                    scope: "".into(),
                    name,
                    labels: Vec::new(),
                    claim: None,
                };
                self.define(id, def, inner, depth)
            }
            TYPEDEF_SCOPED_NAMED => {
                let def = defs.scoped(id).ok_or_else(bad)?;
                let scope = defs.scope(def.scope).ok_or_else(bad)?;
                let labels = self.m.labels.as_ref().and_then(|l| l.get(def.key));
                let d = Def {
                    scope: scope.into(),
                    name: def.name,
                    labels: labels.cloned().unwrap_or_default(),
                    claim: Some(Claim::Identity(def.identity)),
                };
                self.define(id, d, def.inner, depth)
            }
            TYPEDEF_RECORD => {
                let n = c.len()?;
                if n > MAX_RECORD_FIELDS {
                    return Err(bad());
                }
                let mut fields = Vec::with_capacity(n);
                for _ in 0..n {
                    let name = c.name()?;
                    fields.push((name, self.node(child(&mut c)?, depth)?));
                }
                self.graph.record(fields)
            }
            TYPEDEF_ARRAY => self.wrapped(TV_ARRAY, child(&mut c)?, depth),
            TYPEDEF_SET => self.wrapped(TV_SET, child(&mut c)?, depth),
            TYPEDEF_ERROR => self.wrapped(TV_ERROR, child(&mut c)?, depth),
            TYPEDEF_SUPER => self.wrapped(TV_SUPER, child(&mut c)?, depth),
            TYPEDEF_OPTION => self.wrapped(TV_OPTION, child(&mut c)?, depth),
            TYPEDEF_MAP => {
                let (key, val) = (child(&mut c)?, child(&mut c)?);
                let key = self.node(key, depth)?;
                let val = self.node(val, depth)?;
                Ok(self.graph.map(key, val))
            }
            TYPEDEF_UNION => {
                let n = c.len()?;
                if n > MAX_UNION_TYPES {
                    return Err(bad());
                }
                let mut members = Vec::with_capacity(n);
                for _ in 0..n {
                    members.push(self.node(child(&mut c)?, depth)?);
                }
                self.graph.union(members)
            }
            TYPEDEF_REF => {
                let table: [u8; 16] = c.bytes(16)?.try_into().map_err(|_| bad())?;
                let key = self.node(child(&mut c)?, depth)?;
                Ok(self.graph.ref_type(table, key))
            }
            // These refer to no other type.
            TYPEDEF_ENUM | TYPEDEF_DECIMAL => {
                let t = self.m.lookup_type_uncached(id).ok_or_else(bad)?;
                Ok(self.graph.typ(t))
            }
            _ => Err(bad()),
        }
    }

    fn wrapped(&mut self, code: u8, inner: u32, depth: usize) -> Result<usize> {
        let inner = self.node(inner, depth)?;
        self.graph.wrapped(code, inner)
    }

    fn define(&mut self, id: u32, def: Def, inner: u32, depth: usize) -> Result<usize> {
        let d = self.graph.declare(def);
        self.named.insert(id, d);
        let inner = self.node(inner, depth)?;
        self.graph.define(d, inner)?;
        Ok(self.graph.named(d))
    }
}

/// Maps the type IDs of a [`TypeDefs`] table to type IDs in a [`Context`]
/// on demand, caching each mapping (Go's `TypeIDMap`).  Unlike a
/// [`TypeDefsMapper`], it's safe for concurrent use so the users of a
/// table can share it.
pub struct TypeIdMap {
    mapper: Mutex<TypeDefsMapper>,
    defs: Arc<TypeDefs>,
    /// The type ID in the context of each complex type ID in the table
    /// that's been mapped, or 0, which is never the ID of a complex type.
    cache: Vec<AtomicU32>,
}

impl TypeIdMap {
    /// Go's `NewTypeIDMap`.
    pub fn new(sctx: &Context, defs: Arc<TypeDefs>) -> TypeIdMap {
        let cache = (0..defs.n_types()).map(|_| AtomicU32::new(0)).collect();
        TypeIdMap {
            mapper: Mutex::new(TypeDefsMapper::new(sctx, defs.clone())),
            defs,
            cache,
        }
    }

    /// Returns the table whose type IDs the map maps.
    pub fn type_defs(&self) -> &Arc<TypeDefs> {
        &self.defs
    }

    /// Returns why looking up the type with ID `id` failed.
    pub fn error(&self, id: u32) -> Error {
        self.mapper
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .error(id)
    }

    /// Go's `TypeIDMap.LookupID`: the type ID in the context of the type
    /// with ID `id` in the table, or `None` if it can't be mapped.
    pub fn lookup_id(&self, id: u32) -> Option<u32> {
        if id < FIRST_COMPLEX_ID {
            // Primitive type IDs are the same in every context.
            return Some(id);
        }
        let slot = self.cache.get((id - FIRST_COMPLEX_ID) as usize);
        if let Some(slot) = slot {
            let local = slot.load(Ordering::Acquire);
            if local != 0 {
                return Some(local);
            }
        }
        let local = self
            .mapper
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_id(id)?;
        if let Some(slot) = slot {
            slot.store(local, Ordering::Release);
        }
        Some(local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let sctx = Context::new();
        let rec = sctx
            .lookup_type_record(vec![
                Field::new("a", Type::INT64),
                Field::new(
                    "b",
                    sctx.lookup_type_array(
                        &sctx.must_lookup_type_union(&[Type::STRING, Type::NULL]),
                    ),
                ),
            ])
            .unwrap();
        let named = sctx.lookup_type_named("Thing", &rec).unwrap();
        let types = vec![
            rec,
            named.clone(),
            sctx.lookup_type_map(&Type::STRING, &named),
            sctx.lookup_type_enum(vec!["a".into(), "b".into()]),
            sctx.lookup_type_option(&Type::INT64),
            sctx.super_all(),
            sctx.lookup_type_error(&Type::STRING),
            sctx.lookup_type_set(&Type::IP),
            sctx.lookup_type_decimal(10, 2),
        ];
        let mut enc = TypeDefsEncoder::new();
        let ids: Vec<u32> = types.iter().map(|t| enc.lookup_type(t).unwrap()).collect();
        assert_eq!(enc.lookup_type(&types[0]).unwrap(), ids[0]);
        let defs = Arc::new(TypeDefs::from_bytes(&enc.bytes()).unwrap());
        for other in [sctx.clone(), Context::new()] {
            let mut m = TypeDefsMapper::new(&other, defs.clone());
            for (t, &id) in types.iter().zip(&ids) {
                assert_eq!(&m.lookup_type(id).unwrap(), t);
            }
        }
    }

    #[test]
    fn redefinition() {
        let (a, b) = (Context::new(), Context::new());
        let mut enc = TypeDefsEncoder::new();
        enc.lookup_type(&a.lookup_type_named("T", &Type::INT64).unwrap())
            .unwrap();
        assert!(matches!(
            enc.lookup_type(&b.lookup_type_named("T", &Type::STRING).unwrap()),
            Err(Error::Redefined(_))
        ));
        // The same binding in another context is the same type.
        let mut enc = TypeDefsEncoder::new();
        let x = enc
            .lookup_type(&a.lookup_type_named("T", &Type::INT64).unwrap())
            .unwrap();
        let c = Context::new();
        let y = enc
            .lookup_type(&c.lookup_type_named("T", &Type::INT64).unwrap())
            .unwrap();
        assert_eq!(x, y);
        assert_eq!(enc.builder().n_types(), 1);
    }

    /// The encoder refuses a type nested more deeply than the mapper
    /// allows, and the mapper says why it fails on one.
    #[test]
    fn types_nested_too_deeply() {
        let sctx = Context::new();
        let mut t = Type::INT64;
        for _ in 0..MAX_FUSED_TYPE_DEPTH {
            t = sctx.lookup_type_array(&t);
        }
        let mut enc = TypeDefsEncoder::new();
        let id = enc.lookup_type(&t).unwrap();
        let err = enc.lookup_type(&sctx.lookup_type_array(&t)).unwrap_err();
        assert_eq!(err.to_string(), "type nested more than 160020 deep");
        let defs = Arc::new(enc.builder().type_defs().clone());
        let mut m = TypeDefsMapper::new(&Context::new(), defs);
        assert!(m.lookup_type(id).is_some());
        assert!(!m.too_deep());
        // One level more, in a table built without the encoder.
        let mut b = TypeDefsBuilder::new();
        let mut id = Primitive::Int64.id();
        for _ in 0..=MAX_FUSED_TYPE_DEPTH {
            id = b.bind_type_wrapped(TYPEDEF_ARRAY, id);
        }
        let mut m = TypeDefsMapper::new(&Context::new(), Arc::new(b.type_defs().clone()));
        assert!(m.lookup_type(id).is_none());
        assert!(m.too_deep());
        assert_eq!(m.redefined(), None);
    }

    /// A chain of named types too long for the mapper is reported as too
    /// deep, as other types are, not as a malformed table.
    #[test]
    fn named_types_chained_too_deeply() {
        let mut b = TypeDefsBuilder::new();
        let mut id = Primitive::Int64.id();
        for k in 0..=MAX_FUSED_TYPE_DEPTH + 1 {
            let (named, patch) = b.declare_type_named(&format!("n{k}")).unwrap();
            b.bind_type_named(patch, id);
            id = named;
        }
        let mut m = TypeDefsMapper::new(&Context::new(), Arc::new(b.type_defs().clone()));
        assert!(m.lookup_type(id).is_none());
        assert!(m.too_deep());
    }

    /// A lookup that fails leaves the encoder as it was, so a named type
    /// it declared isn't left in the table unbound, or remembered.
    #[test]
    fn failed_lookups_change_nothing() {
        let sctx = Context::new();
        let mut t = Type::INT64;
        for _ in 0..=MAX_FUSED_TYPE_DEPTH {
            t = sctx.lookup_type_array(&t);
        }
        let named = sctx.lookup_type_named("T", &t).unwrap();
        let rec = sctx
            .lookup_type_record(vec![crate::Field::new("a", named.clone())])
            .unwrap();
        let mut enc = TypeDefsEncoder::new();
        let id = enc.lookup_type(&Type::INT64).unwrap();
        assert_eq!(id, Primitive::Int64.id());
        for ty in [&rec, &named, &rec] {
            assert!(enc.lookup_type(ty).is_err());
            assert_eq!(enc.builder().n_types(), 0);
        }
        // T binds to another type in another context.
        let c = Context::new();
        let other = c.lookup_type_named("T", &Type::STRING).unwrap();
        let id = enc.lookup_type(&other).unwrap();
        assert_eq!(enc.builder().n_types(), 1);
        let defs = Arc::new(enc.builder().type_defs().clone());
        let got = TypeDefsMapper::new(&Context::new(), defs).lookup_type(id);
        assert_eq!(
            got.unwrap(),
            c.lookup_type_named("T", &Type::STRING).unwrap()
        );
    }

    fn table(typedefs: &[Vec<u8>]) -> Vec<u8> {
        let mut buf = Vec::new();
        put_uvarint(&mut buf, typedefs.len() as u64);
        let mut off = 0;
        for t in typedefs {
            put_uvarint(&mut buf, off as u64);
            off += t.len();
        }
        for t in typedefs {
            buf.extend_from_slice(t);
        }
        buf
    }

    fn named(name: &str, inner: u32) -> Vec<u8> {
        let mut b = vec![TYPEDEF_NAMED];
        put_name(&mut b, name);
        b.extend_from_slice(&inner.to_be_bytes());
        b
    }

    #[test]
    fn recursive_named() {
        // list={next:list|null} as Go writes it: the named typedef first,
        // referring forward to its underlying record type.
        let mut union = vec![TYPEDEF_UNION];
        put_uvarint(&mut union, 2);
        put_uvarint(&mut union, 48);
        put_uvarint(&mut union, u64::from(Primitive::Null.id()));
        let mut rec = vec![TYPEDEF_RECORD];
        put_uvarint(&mut rec, 1);
        put_name(&mut rec, "next");
        put_uvarint(&mut rec, 49);
        let buf = table(&[named("list", 50), union, rec]);
        let defs = Arc::new(TypeDefs::from_bytes(&buf).unwrap());
        let sctx = Context::new();
        let list = TypeDefsMapper::new(&sctx, defs.clone())
            .lookup_type(48)
            .unwrap();
        assert_eq!(format!("{list:?}"), "list={next:list|null}");
        // Mapping the table again, into the same context or another, gives
        // an equal type, and comparing them terminates.
        let again = TypeDefsMapper::new(&sctx, defs.clone())
            .lookup_type(48)
            .unwrap();
        assert_eq!(list, again);
        let other = TypeDefsMapper::new(&Context::new(), defs)
            .lookup_type(48)
            .unwrap();
        assert_eq!(list, other);
        // A named type can't refer to itself through named types alone.
        let buf = table(&[named("x", 48)]);
        let defs = Arc::new(TypeDefs::from_bytes(&buf).unwrap());
        assert!(TypeDefsMapper::new(&Context::new(), defs)
            .lookup_type(48)
            .is_none());
        // Nor can a malformed table refer forward from a type but a named
        // type.
        let mut arr = vec![TYPEDEF_ARRAY];
        put_uvarint(&mut arr, 48);
        let defs = Arc::new(TypeDefs::from_bytes(&table(&[arr])).unwrap());
        assert!(TypeDefsMapper::new(&Context::new(), defs)
            .lookup_type(48)
            .is_none());
    }

    #[test]
    fn mapped_rebinding_fails() {
        let sctx = Context::new();
        sctx.lookup_type_named("foo", &Type::INT64).unwrap();
        let defs = |inner: Primitive| {
            Arc::new(TypeDefs::from_bytes(&table(&[named("foo", inner.id())])).unwrap())
        };
        assert!(TypeDefsMapper::new(&sctx, defs(Primitive::String))
            .lookup_type(48)
            .is_none());
        let mut m = TypeDefsMapper::new(&sctx, defs(Primitive::String));
        assert!(m.lookup_type(48).is_none());
        assert_eq!(m.redefined(), Some("foo"));
        let foo = TypeDefsMapper::new(&sctx, defs(Primitive::Int64))
            .lookup_type(48)
            .unwrap();
        assert_eq!(foo.type_id(), 48);
    }

    #[test]
    fn failed_mapping_forgets_its_names() {
        // The loop A={b:B|null} and B={a:A|null}, where B's record is
        // malformed if `dup` (it has field a twice), so mapping it fails
        // after A and B are declared.  Go binds A and B to missing, so a
        // later valid table of them fails as a redefinition.
        let loop_table = |dup: bool| {
            let union = |id: u64| {
                let mut b = vec![TYPEDEF_UNION];
                put_uvarint(&mut b, 2);
                put_uvarint(&mut b, id);
                put_uvarint(&mut b, u64::from(Primitive::Null.id()));
                b
            };
            let rec = |field: &str, id: u64, n: u64| {
                let mut b = vec![TYPEDEF_RECORD];
                put_uvarint(&mut b, n);
                for _ in 0..n {
                    put_name(&mut b, field);
                    put_uvarint(&mut b, id);
                }
                b
            };
            let buf = table(&[
                named("A", 51),
                named("B", 53),
                union(49),
                rec("b", 50, 1),
                union(48),
                rec("a", 52, if dup { 2 } else { 1 }),
            ]);
            Arc::new(TypeDefs::from_bytes(&buf).unwrap())
        };
        let sctx = Context::new();
        assert!(TypeDefsMapper::new(&sctx, loop_table(true))
            .lookup_type(48)
            .is_none());
        assert!(sctx.lookup_by_name("A").is_none());
        assert!(sctx.lookup_by_name("B").is_none());
        let a = TypeDefsMapper::new(&sctx, loop_table(false))
            .lookup_type(48)
            .unwrap();
        assert_eq!(a.to_string(), "A");
        assert_eq!(format!("{a:?}"), "A={b:(B={a:A|null})|null}");
    }

    /// The table of `A={b:B|null}` and `B={a:A|null}`, and the ID of `A`
    /// in it, with `A` first or `B` first.
    fn mutual(a_first: bool) -> (Arc<TypeDefs>, u32) {
        let c = Context::new();
        let (a, pa) = c.declare_type_named("A").unwrap();
        let (b, pb) = c.declare_type_named("B").unwrap();
        let (ta, tb) = (Type::Named(a.clone()), Type::Named(b.clone()));
        let ra = c.must_lookup_type_record(vec![Field::new("b", c.nullable(&tb))]);
        let rb = c.must_lookup_type_record(vec![Field::new("a", c.nullable(&ta))]);
        c.bind_type_named(pa.unwrap(), &ra).unwrap();
        c.bind_type_named(pb.unwrap(), &rb).unwrap();
        let mut enc = TypeDefsEncoder::new();
        let id = enc.lookup_type(if a_first { &ta } else { &tb }).unwrap();
        (Arc::new(TypeDefs::from_bytes(&enc.bytes()).unwrap()), id)
    }

    #[test]
    fn concurrent_mutually_recursive_mappers_succeed() {
        // Each thread maps the loop from a different root.  In Go, each
        // declares its root and waits for the other to bind the other name,
        // and they deadlock.  Here both succeed, and the context stays
        // usable (see port/DIVERGENCES.md).
        let tables = [mutual(true), mutual(false)];
        for _ in 0..1000 {
            let sctx = Context::new();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let (tx, rx) = std::sync::mpsc::channel();
            for (defs, id) in tables.iter().cloned() {
                let (sctx, barrier, tx) = (sctx.clone(), barrier.clone(), tx.clone());
                std::thread::spawn(move || {
                    let mut m = TypeDefsMapper::new(&sctx, defs);
                    barrier.wait();
                    tx.send(m.lookup_type(id).map(|t| t.to_string())).unwrap();
                });
            }
            let mut got = Vec::new();
            for _ in 0..2 {
                got.push(
                    rx.recv_timeout(std::time::Duration::from_secs(10))
                        .expect("deadlock"),
                );
            }
            got.sort();
            assert_eq!(got, [Some("A".into()), Some("B".into())]);
            for (defs, id) in tables.iter().cloned() {
                assert!(TypeDefsMapper::new(&sctx, defs).lookup_type(id).is_some());
            }
        }
    }
}
