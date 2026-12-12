//! The seam between this crate and the `superdb` crate's types.
//!
//! Go's vector package holds `super.Type` pointers interned by a
//! `super.Context` and compares types by identity.  The `superdb` crate
//! doesn't have a Context yet: its [`Type`] is a structural value (cheap to
//! clone, compared structurally with a pointer-equality fast path).  Task
//! P0-3 will make `superdb` match Go's Context interning and type IDs.
//!
//! So that P0-3 can land underneath this crate without rewriting it, this
//! module is the only one that looks inside a `superdb::Type`.  The rest of
//! the crate
//!
//! * holds types as the handle [`Type`] and compares them with `==`, which is
//!   Go's identity comparison once types are interned,
//! * takes types apart only through [`view`] and the helpers below, and
//! * creates types and type IDs only through the [`Context`] stand-in.
//!
//! When P0-3 lands, [`Context`], [`TypeDefs`] and [`TypeIdMap`] should become
//! re-exports of (or thin forwards to) `superdb`'s, and [`view`] should
//! follow any change to `Type`'s representation.
//!
//! Go source: the parts of the root package (`context.go`, `type.go`,
//! `complex.go`, `primitive.go`) that the vector package uses.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};

pub use superdb::{Field, Primitive, Type};

/// The lowest type ID of a complex type (Go's `super.IDTypeComplex`).
pub const ID_TYPE_COMPLEX: u32 = 48;

/// Go's `super.OptionSomeTag`.
pub const OPTION_SOME_TAG: u32 = 0;
/// Go's `super.OptionNoneTag`.
pub const OPTION_NONE_TAG: u32 = 1;

/// A view of the structure of a type, which is the only way the rest of this
/// crate takes a type apart.
#[derive(Clone, Copy, Debug)]
pub enum TypeView<'a> {
    /// A primitive type.
    Primitive(Primitive),
    /// A record type and its fields.
    Record(&'a [Field]),
    /// An array type and its element type.
    Array(&'a Type),
    /// A set type and its element type.
    Set(&'a Type),
    /// A map type and its key and value types.
    Map(&'a Type, &'a Type),
    /// A union type and its member types in tag order.
    Union(&'a [Type]),
    /// An enum type and its symbols.
    Enum(&'a [String]),
    /// An error type and the type of its values.
    Error(&'a Type),
    /// A named type, its name and its underlying type.
    Named(&'a str, &'a Type),
    /// A super type and its fused type.
    Super(&'a Type),
    /// An option type and the type of its values.
    Option(&'a Type),
    /// A decimal type (whose values are reserved).
    Decimal,
}

/// Returns the structure of `t`.
pub fn view(t: &Type) -> TypeView<'_> {
    match t {
        Type::Primitive(p) => TypeView::Primitive(*p),
        Type::Record(fields) => TypeView::Record(fields),
        Type::Array(e) => TypeView::Array(e),
        Type::Set(e) => TypeView::Set(e),
        Type::Map(kv) => TypeView::Map(&kv.0, &kv.1),
        Type::Union(types) => TypeView::Union(types),
        Type::Enum(symbols) => TypeView::Enum(symbols),
        Type::Error(t) => TypeView::Error(t),
        Type::Named(n) => TypeView::Named(n.name(), n.inner()),
        Type::Super(t) => TypeView::Super(t),
        Type::Option(t) => TypeView::Option(t),
        Type::Decimal(..) => TypeView::Decimal,
    }
}

/// Go's `super.TypeUnder`: `t` with any named types around it removed.
///
/// Go also removes ref types (`super.TypeRef`), which `superdb` doesn't have
/// yet (see the crate docs).
pub fn type_under(t: &Type) -> &Type {
    t.under()
}

/// Go's `super.InnerType`: the element type of an array or set type.
pub fn inner_type(t: &Type) -> Option<&Type> {
    match view(type_under(t)) {
        TypeView::Array(e) | TypeView::Set(e) => Some(e),
        _ => None,
    }
}

/// Go's `TypeUnion.TagOf`: the tag of `member` in union type `union`, or
/// `None` if it isn't a member (or `union` isn't a union type).
pub fn union_tag_of(union: &Type, member: &Type) -> Option<usize> {
    match view(union) {
        TypeView::Union(types) => types.iter().position(|t| t == member),
        _ => None,
    }
}

/// The member types of union type `t` in tag order.
///
/// # Panics
///
/// Panics if `t` isn't a union type.
pub fn union_types(t: &Type) -> &[Type] {
    match view(t) {
        TypeView::Union(types) => types,
        _ => panic!("not a union type: {t}"),
    }
}

/// The fields of record type `t`.
///
/// # Panics
///
/// Panics if `t` isn't a record type.
pub fn record_fields(t: &Type) -> &[Field] {
    match view(t) {
        TypeView::Record(fields) => fields,
        _ => panic!("not a record type: {t}"),
    }
}

/// The inner type of option type `t` (Go's `TypeOption.Type`).
///
/// # Panics
///
/// Panics if `t` isn't an option type.
pub fn option_inner(t: &Type) -> &Type {
    match view(t) {
        TypeView::Option(inner) => inner,
        _ => panic!("not an option type: {t}"),
    }
}

/// The fused type of super type `t` (Go's `TypeSuper.Type`).
///
/// # Panics
///
/// Panics if `t` isn't a super type.
pub fn super_inner(t: &Type) -> &Type {
    match view(t) {
        TypeView::Super(inner) => inner,
        _ => panic!("not a super type: {t}"),
    }
}

/// Go's `super.IsUnimplemented`: true if `t` is a reserved primitive type (or
/// a decimal type) whose values aren't implemented yet.
pub fn is_unimplemented(t: &Type) -> bool {
    match view(type_under(t)) {
        TypeView::Primitive(p) => !p.has_body() && p != Primitive::Any,
        TypeView::Decimal => true,
        _ => false,
    }
}

/// Returns the SUP text of `t` (Go's `sup.FormatType`).
pub fn format_type(t: &Type) -> String {
    t.to_string()
}

/// Decodes the body of a value of type `t` into a `superdb` value.
///
/// # Panics
///
/// Panics if `body` isn't a valid body of `t`.
pub fn decode_value(t: &Type, body: &[u8]) -> superdb::Value {
    superdb::Value::decode(t, body)
        .unwrap_or_else(|err| panic!("bad body of type {t}: {err} ({body:?})"))
}

/// Returns the body of `v`.
///
/// # Panics
///
/// Panics if `v` can't be encoded (e.g., a union value whose type isn't a
/// member of its union type).
pub fn encode_value(v: &superdb::Value) -> Vec<u8> {
    let mut b = Vec::new();
    v.encode_body(&mut b)
        .unwrap_or_else(|err| panic!("can't encode value {v}: {err}"));
    b
}

/// Go's `super.DuplicateFieldError`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateFieldError {
    /// The name (or dotted path) of the duplicate field.
    pub name: String,
}

impl fmt::Display for DuplicateFieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "duplicate field: {:?}", self.name)
    }
}

impl std::error::Error for DuplicateFieldError {}

/// A stand-in for Go's `super.Context`, with only the methods the vector
/// package uses, until P0-3 gives `superdb` a Context.
///
/// Like Go's, it assigns each complex type a type ID (from
/// [`ID_TYPE_COMPLEX`] up) when the type is first looked up, so the
/// [`TypeValue`](crate::TypeValue) vector can hold type IDs as Go's does.
/// Primitive types have their BSUP IDs.  Since `superdb` types are
/// structural, a type "from another context" is any type, and translating it
/// into this context just gives it an ID here.  Cloning a `Context` clones a
/// reference to it (Go's `*super.Context`).
#[derive(Clone, Default)]
pub struct Context(Arc<RwLock<Table>>);

#[derive(Default)]
struct Table {
    /// The complex types, where `types[k]` has ID `ID_TYPE_COMPLEX + k`.
    types: Vec<Type>,
    ids: HashMap<Type, u32>,
}

impl Table {
    /// Returns the ID of `t`, entering it (and the complex types in it, as
    /// Go's Context does) if it's new.
    fn enter(&mut self, t: &Type) -> u32 {
        if let TypeView::Primitive(p) = view(t) {
            return p.id();
        }
        if let Some(&id) = self.ids.get(t) {
            return id;
        }
        match view(t) {
            TypeView::Record(fields) => fields.iter().for_each(|f| {
                self.enter(&f.ty);
            }),
            TypeView::Array(e)
            | TypeView::Set(e)
            | TypeView::Error(e)
            | TypeView::Super(e)
            | TypeView::Option(e) => {
                self.enter(e);
            }
            TypeView::Map(k, v) => {
                self.enter(k);
                self.enter(v);
            }
            TypeView::Union(types) => types.iter().for_each(|t| {
                self.enter(t);
            }),
            // Don't enter the inner type of a named type, which may be
            // recursive.
            TypeView::Named(..) | TypeView::Enum(_) | TypeView::Decimal => {}
            TypeView::Primitive(_) => unreachable!(),
        }
        // A recursive type may have entered t.
        if let Some(&id) = self.ids.get(t) {
            return id;
        }
        let id = ID_TYPE_COMPLEX + self.types.len() as u32;
        self.types.push(t.clone());
        self.ids.insert(t.clone(), id);
        id
    }
}

impl fmt::Debug for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Context({} types)", self.n_types())
    }
}

impl Context {
    /// Returns a new, empty context (Go's `super.NewContext`).
    pub fn new() -> Context {
        Context::default()
    }

    /// Returns true if `a` and `b` are the same context.
    pub fn ptr_eq(a: &Context, b: &Context) -> bool {
        Arc::ptr_eq(&a.0, &b.0)
    }

    fn enter(&self, t: Type) -> Type {
        self.0.write().unwrap().enter(&t);
        t
    }

    /// Returns the number of complex types in the context (Go's
    /// `sctx.TypeDefs().NTypes()`).
    pub fn n_types(&self) -> usize {
        self.0.read().unwrap().types.len()
    }

    /// Go's `LocalTypeID`: the type ID of `t` in the context, entering `t`
    /// if it's new.
    pub fn local_type_id(&self, t: &Type) -> u32 {
        if let TypeView::Primitive(p) = view(t) {
            return p.id();
        }
        if let Some(&id) = self.0.read().unwrap().ids.get(t) {
            return id;
        }
        self.0.write().unwrap().enter(t)
    }

    /// Go's `LookupType`: the type with ID `id`.
    pub fn lookup_type(&self, id: u32) -> Result<Type, String> {
        if id < ID_TYPE_COMPLEX {
            return Primitive::from_id(id)
                .map(Type::Primitive)
                .ok_or_else(|| format!("no type with ID {id}"));
        }
        self.0
            .read()
            .unwrap()
            .types
            .get((id - ID_TYPE_COMPLEX) as usize)
            .cloned()
            .ok_or_else(|| format!("no type with ID {id}"))
    }

    /// Go's `LookupTypeRecord`.
    pub fn lookup_type_record(&self, fields: Vec<Field>) -> Result<Type, DuplicateFieldError> {
        for (i, f) in fields.iter().enumerate() {
            if fields[..i].iter().any(|g| g.name == f.name) {
                return Err(DuplicateFieldError {
                    name: f.name.clone(),
                });
            }
        }
        Ok(self.enter(Type::record(fields).expect("fields are unique")))
    }

    /// Go's `MustLookupTypeRecord`.
    pub fn must_lookup_type_record(&self, fields: Vec<Field>) -> Type {
        self.lookup_type_record(fields)
            .unwrap_or_else(|err| panic!("{err}"))
    }

    /// Go's `LookupTypeArray`.
    pub fn lookup_type_array(&self, elem: &Type) -> Type {
        self.enter(Type::array(elem.clone()))
    }

    /// Go's `LookupTypeSet`.
    pub fn lookup_type_set(&self, elem: &Type) -> Type {
        self.enter(Type::set(elem.clone()))
    }

    /// Go's `LookupTypeMap`.
    pub fn lookup_type_map(&self, key: &Type, val: &Type) -> Type {
        self.enter(Type::map(key.clone(), val.clone()))
    }

    /// Go's `LookupTypeError`.
    pub fn lookup_type_error(&self, t: &Type) -> Type {
        self.enter(Type::error(t.clone()))
    }

    /// Go's `LookupTypeOption`.
    ///
    /// # Panics
    ///
    /// Panics if `t` can't be the inner type of an option.
    pub fn lookup_type_option(&self, t: &Type) -> Type {
        self.enter(Type::option(t.clone()).unwrap_or_else(|err| panic!("{err}")))
    }

    /// Go's `LookupTypeSuper`.
    pub fn lookup_type_super(&self, t: &Type) -> Type {
        self.enter(Type::super_of(t.clone()))
    }

    /// Go's `LookupTypeUnion`: the union of `types` sorted in canonical
    /// order, or `None` if one of them is a union.  As in Go, the types
    /// aren't de-duplicated and a union may have one type.
    pub fn lookup_type_union(&self, types: &[Type]) -> Option<Type> {
        if types.iter().any(|t| matches!(view(t), TypeView::Union(_))) {
            return None;
        }
        let mut types = types.to_vec();
        types.sort_by(superdb::compare_types);
        Some(self.enter(Type::Union(types.into())))
    }

    /// Go's `MustLookupTypeUnion`.
    pub fn must_lookup_type_union(&self, types: &[Type]) -> Type {
        self.lookup_type_union(types)
            .unwrap_or_else(|| panic!("bad union types: {types:?}"))
    }

    /// Go's `UnionMissing`: the union of `t` (or the members of union `t`)
    /// and `missing`.
    pub fn union_missing(&self, t: &Type) -> Type {
        if *t == Type::MISSING {
            panic!("cannot create none-only union");
        }
        let mut types = match view(t) {
            TypeView::Union(members) => {
                if members.contains(&Type::MISSING) {
                    return t.clone();
                }
                members.to_vec()
            }
            _ => vec![t.clone()],
        };
        types.push(Type::MISSING);
        self.must_lookup_type_union(&types)
    }

    /// Go's `LookupByValue`: the type whose type value is `tv`.
    pub fn lookup_by_value(&self, tv: &[u8]) -> Result<Type, String> {
        superdb::decode_type_value(tv)
            .map(|t| self.enter(t))
            .map_err(|err| format!("bad type value encoding: {err}"))
    }

    /// Go's `LookupTypeValue`: the body of the type value of `t`.
    pub fn lookup_type_value(&self, t: &Type) -> Vec<u8> {
        superdb::encode_type_value(t).unwrap_or_else(|err| panic!("bad type {t}: {err}"))
    }

    /// Go's `NewUnimplemented`: the value used in place of a value of type
    /// `t` whose type is reserved but not yet implemented, an error wrapping
    /// `{unimplemented:<t>,bytes:<bytes>}`.  Returns the value's type and
    /// body.
    pub fn new_unimplemented(&self, t: &Type, bytes: &[u8]) -> (Type, Vec<u8>) {
        let rec = self.must_lookup_type_record(vec![
            Field::new("unimplemented", Type::TYPE),
            Field::new("bytes", Type::BYTES),
        ]);
        let err = self.lookup_type_error(&rec);
        let mut b = crate::scode::Builder::new();
        b.append(&self.lookup_type_value(t));
        b.append(bytes);
        (err, b.bytes().to_vec())
    }

    /// Go's `TypeDefsSnapshot`: a table of the context's types with their
    /// IDs in the context.
    pub fn type_defs_snapshot(&self) -> Arc<TypeDefs> {
        Arc::new(TypeDefs {
            types: self.0.read().unwrap().types.clone(),
        })
    }
}

/// A stand-in for Go's `super.TypeDefs`, a table of types with IDs from
/// [`ID_TYPE_COMPLEX`] up that's independent of any context (e.g., the
/// typedefs of a BSUP frame).  Go's table holds encoded typedefs so that
/// types are created in a context only when they're used; this stand-in
/// holds `superdb` types, which belong to no context.
#[derive(Clone, Debug, Default)]
pub struct TypeDefs {
    types: Vec<Type>,
}

impl TypeDefs {
    /// Returns an empty table.
    pub fn new() -> TypeDefs {
        TypeDefs::default()
    }

    /// Returns the ID of `t` in the table, adding `t` if it's new (Go's
    /// `TypeDefsEncoder.LookupType`).
    pub fn lookup_type(&mut self, t: &Type) -> u32 {
        if let TypeView::Primitive(p) = view(t) {
            return p.id();
        }
        if let Some(k) = self.types.iter().position(|u| u == t) {
            return ID_TYPE_COMPLEX + k as u32;
        }
        self.types.push(t.clone());
        ID_TYPE_COMPLEX + self.types.len() as u32 - 1
    }

    /// Returns the number of complex types in the table.
    pub fn n_types(&self) -> usize {
        self.types.len()
    }

    /// Returns the type with ID `id`.
    pub fn type_of(&self, id: u32) -> Option<Type> {
        if id < ID_TYPE_COMPLEX {
            return Primitive::from_id(id).map(Type::Primitive);
        }
        self.types.get((id - ID_TYPE_COMPLEX) as usize).cloned()
    }
}

/// Go's `super.TypeIDMap`: maps the type IDs of a [`TypeDefs`] table to type
/// IDs in a [`Context`] on demand, caching each mapping.  It's safe for
/// concurrent use so the users of a table can share it.
pub struct TypeIdMap {
    sctx: Context,
    defs: Arc<TypeDefs>,
    /// The type ID in the context of each complex type ID in the table
    /// that's been mapped, or 0, which is never the ID of a complex type.
    cache: Vec<AtomicU32>,
    mu: Mutex<()>,
}

impl TypeIdMap {
    /// Go's `NewTypeIDMap`.
    pub fn new(sctx: &Context, defs: Arc<TypeDefs>) -> TypeIdMap {
        let cache = (0..defs.n_types()).map(|_| AtomicU32::new(0)).collect();
        TypeIdMap {
            sctx: sctx.clone(),
            defs,
            cache,
            mu: Mutex::new(()),
        }
    }

    /// Returns the table whose type IDs the map maps.
    pub fn type_defs(&self) -> &Arc<TypeDefs> {
        &self.defs
    }

    /// Returns the type ID in the context of the type with ID `id` in the
    /// table, or `None` if there's no such type.
    pub fn lookup_id(&self, id: u32) -> Option<u32> {
        if id < ID_TYPE_COMPLEX {
            // Primitive type IDs are the same in every context.
            return Some(id);
        }
        let slot = self.cache.get((id - ID_TYPE_COMPLEX) as usize);
        if let Some(local) = slot.map(|s| s.load(Ordering::Acquire))
            && local != 0
        {
            return Some(local);
        }
        let _guard = self.mu.lock().unwrap();
        let local = self.sctx.local_type_id(&self.defs.type_of(id)?);
        if let Some(slot) = slot {
            slot.store(local, Ordering::Release);
        }
        Some(local)
    }
}
