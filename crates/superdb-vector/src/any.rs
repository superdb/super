//! The vector interface.
//!
//! Go source: `vector/any.go`.
//!
//! Go's `vector.Any` is an interface implemented by about thirty pointer
//! types, and the package (and the runtime) take vectors apart with type
//! switches.  Every implementation is in the vector package, so the set is
//! closed, and [`Any`] is an enum with a variant per Go type, each holding
//! an [`Arc`] of the Go struct (or, for the vectors that are only a length,
//! the struct itself).  A type switch is a `match`, the interface methods
//! dispatch with a `match` rather than a virtual call, cloning a vector is a
//! reference-count increment (Go shares vectors by pointer), and vectors are
//! `Send + Sync` for the runtime's parallel operators.
//!
//! Go's `nil` vector (e.g., a result dropped by an expression) is
//! `Option<Any>` where it can occur.

use std::sync::Arc;

use crate::scode::{self, Builder};
use crate::types::Type;
use crate::*;

/// A vector of super-structured values (Go's `vector.Any`).
#[derive(Clone)]
#[allow(missing_docs)]
pub enum Any {
    Int(Arc<Int>),
    Uint(Arc<Uint>),
    Float(Arc<Float>),
    Bool(Arc<Bool>),
    Bytes(Arc<Bytes>),
    String(Arc<StringVec>),
    Ip(Arc<Ip>),
    Net(Arc<Net>),
    Uuid(Arc<Uuid>),
    TypeValue(Arc<TypeValue>),
    Enum(Arc<Enum>),
    Null(Null),
    Missing(Missing),
    None(NoneVec),
    Empty(Arc<Empty>),
    TypeOnly(Arc<TypeOnly>),
    Record(Arc<Record>),
    Array(Arc<Array>),
    Set(Arc<Set>),
    Map(Arc<Map>),
    Union(Arc<Union>),
    Dynamic(Arc<Dynamic>),
    Error(Arc<Error>),
    Named(Arc<Named>),
    Super(Arc<Super>),
    Option(Arc<OptionVec>),
    Const(Arc<Const>),
    Dict(Arc<Dict>),
    View(Arc<View>),
    NoRip(Arc<NoRip>),
    Labeled(Arc<Labeled>),
    Control(Arc<Control>),
}

macro_rules! from_arc {
    ($($variant:ident($t:ty)),* $(,)?) => {
        $(
            impl From<$t> for Any {
                fn from(v: $t) -> Any {
                    Any::$variant(Arc::new(v))
                }
            }
            impl From<Arc<$t>> for Any {
                fn from(v: Arc<$t>) -> Any {
                    Any::$variant(v)
                }
            }
        )*
    };
}

from_arc!(
    Int(Int),
    Uint(Uint),
    Float(Float),
    Bool(Bool),
    Bytes(Bytes),
    String(StringVec),
    Ip(Ip),
    Net(Net),
    Uuid(Uuid),
    TypeValue(TypeValue),
    Enum(Enum),
    Empty(Empty),
    TypeOnly(TypeOnly),
    Record(Record),
    Array(Array),
    Set(Set),
    Map(Map),
    Union(Union),
    Dynamic(Dynamic),
    Error(Error),
    Named(Named),
    Super(Super),
    Option(OptionVec),
    Const(Const),
    Dict(Dict),
    View(View),
    NoRip(NoRip),
    Labeled(Labeled),
    Control(Control),
);

impl From<Null> for Any {
    fn from(v: Null) -> Any {
        Any::Null(v)
    }
}

impl From<Missing> for Any {
    fn from(v: Missing) -> Any {
        Any::Missing(v)
    }
}

impl From<NoneVec> for Any {
    fn from(v: NoneVec) -> Any {
        Any::None(v)
    }
}

impl Any {
    /// Returns the type of the vector's values.
    ///
    /// # Panics
    ///
    /// Panics for a [`Dynamic`], whose values have different types (see
    /// [`Dynamic::type_of`]), and for an end-of-stream [`Labeled`].
    pub fn typ(&self) -> Type {
        // A loop, not recursion, through vectors that wrap a vector of
        // their type, however deeply they nest.
        let mut vec = self;
        loop {
            vec = match vec {
                Any::Const(v) => &v.any,
                Any::Dict(v) => &v.any,
                Any::View(v) => &v.any,
                Any::NoRip(v) => &v.any,
                Any::Labeled(v) => v.any.as_ref().expect("end of stream"),
                Any::Control(v) => &v.any,
                _ => return vec.typ_here(),
            }
        }
    }

    fn typ_here(&self) -> Type {
        match self {
            Any::Int(v) => v.typ.clone(),
            Any::Uint(v) => v.typ.clone(),
            Any::Float(v) => v.typ.clone(),
            Any::Bool(_) => Type::BOOL,
            Any::Bytes(_) => Type::BYTES,
            Any::String(_) => Type::STRING,
            Any::Ip(_) => Type::IP,
            Any::Net(_) => Type::NET,
            Any::Uuid(_) => Type::UUID,
            Any::TypeValue(_) => Type::TYPE,
            Any::Enum(v) => v.typ.clone(),
            Any::Null(_) => Type::NULL,
            Any::Missing(_) => Type::MISSING,
            Any::None(_) => Type::NONE,
            Any::Empty(v) => v.typ.clone(),
            Any::TypeOnly(v) => v.typ.clone(),
            Any::Record(v) => v.typ.clone(),
            Any::Array(v) => v.typ.clone(),
            Any::Set(v) => v.typ.clone(),
            Any::Map(v) => v.typ.clone(),
            Any::Union(v) => v.typ.clone(),
            Any::Dynamic(_) => panic!("can't call Type() on a vector.Dynamic"),
            Any::Error(v) => v.typ.clone(),
            Any::Named(v) => v.typ.clone(),
            Any::Super(v) => v.typ.clone(),
            Any::Option(v) => v.typ.clone(),
            Any::Const(_)
            | Any::Dict(_)
            | Any::View(_)
            | Any::NoRip(_)
            | Any::Labeled(_)
            | Any::Control(_) => unreachable!("typ unwraps it"),
        }
    }

    /// Returns the kind of the vector.
    pub fn kind(&self) -> Kind {
        // A loop, as in typ.  A named vector embeds its vector in Go, so
        // its kind is the kind of its vector.
        let mut vec = self;
        loop {
            vec = match vec {
                Any::Named(v) => &v.any,
                Any::Const(v) => &v.any,
                Any::Dict(v) => &v.any,
                Any::View(v) => &v.any,
                Any::NoRip(v) => &v.any,
                Any::Labeled(v) => v.any.as_ref().expect("end of stream"),
                Any::Control(v) => &v.any,
                _ => return vec.kind_here(),
            }
        }
    }

    fn kind_here(&self) -> Kind {
        match self {
            Any::Int(_) => Kind::Int,
            Any::Uint(_) => Kind::Uint,
            Any::Float(_) => Kind::Float,
            Any::Bool(_) => Kind::Bool,
            Any::Bytes(_) => Kind::Bytes,
            Any::String(_) => Kind::String,
            Any::Ip(_) => Kind::Ip,
            Any::Net(_) => Kind::Net,
            Any::Uuid(_) => Kind::Uuid,
            Any::TypeValue(_) => Kind::Type,
            Any::Enum(_) => Kind::Enum,
            Any::Null(_) => Kind::Null,
            Any::Missing(_) => Kind::Missing,
            Any::None(_) => Kind::None,
            Any::Empty(v) => kind_of(&v.typ),
            Any::TypeOnly(v) => kind_of(&v.typ),
            Any::Record(_) => Kind::Record,
            Any::Array(_) => Kind::Array,
            Any::Set(_) => Kind::Set,
            Any::Map(_) => Kind::Map,
            Any::Union(_) => Kind::Union,
            Any::Dynamic(_) => Kind::Invalid,
            Any::Error(_) => Kind::Error,
            Any::Super(_) => Kind::Super,
            Any::Option(_) => Kind::Option,
            Any::Named(_)
            | Any::Const(_)
            | Any::Dict(_)
            | Any::View(_)
            | Any::NoRip(_)
            | Any::Labeled(_)
            | Any::Control(_) => unreachable!("kind unwraps it"),
        }
    }

    /// Returns the number of values in the vector.
    pub fn len(&self) -> u32 {
        // A loop, as in typ.
        let mut vec = self;
        loop {
            vec = match vec {
                Any::Error(v) => &v.vals,
                Any::Named(v) => &v.any,
                Any::Option(v) => &v.any,
                Any::NoRip(v) => &v.any,
                Any::Control(v) => &v.any,
                _ => return vec.len_here(),
            }
        }
    }

    fn len_here(&self) -> u32 {
        match self {
            Any::Int(v) => v.len(),
            Any::Uint(v) => v.len(),
            Any::Float(v) => v.len(),
            Any::Bool(v) => v.bits.len(),
            Any::Bytes(v) => v.len(),
            Any::String(v) => v.len(),
            Any::Ip(v) => v.len(),
            Any::Net(v) => v.len(),
            Any::Uuid(v) => v.len(),
            Any::TypeValue(v) => v.len(),
            Any::Enum(v) => v.uint.len(),
            Any::Null(v) => v.len,
            Any::Missing(v) => v.len,
            Any::None(v) => v.len,
            Any::Empty(_) => 0,
            Any::TypeOnly(v) => v.len,
            Any::Record(v) => v.len,
            Any::Array(v) => v.len(),
            Any::Set(v) => v.len(),
            Any::Map(v) => v.len(),
            Any::Union(v) => v.len(),
            Any::Dynamic(v) => v.len(),
            Any::Super(v) => v.values.len(),
            Any::Const(v) => v.len,
            Any::Dict(v) => v.index.len() as u32,
            Any::View(v) => v.index.len() as u32,
            Any::Labeled(v) => v.len(),
            Any::Error(_) | Any::Named(_) | Any::Option(_) | Any::NoRip(_) | Any::Control(_) => {
                unreachable!("len unwraps it")
            }
        }
    }

    /// Returns true if the vector has no values.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Appends the value at `slot` to `b` as a tagged value.
    pub fn serialize(&self, b: &mut Builder, slot: u32) {
        // Vectors with parts serialize through their parts' serialize, so
        // they grow the stack as they nest, which a primitive vector
        // needn't.
        match self {
            Any::Record(_)
            | Any::Array(_)
            | Any::Set(_)
            | Any::Map(_)
            | Any::Union(_)
            | Any::Dynamic(_)
            | Any::Error(_)
            | Any::Named(_)
            | Any::Super(_)
            | Any::Option(_)
            | Any::Const(_)
            | Any::Dict(_)
            | Any::View(_)
            | Any::NoRip(_)
            | Any::Labeled(_)
            | Any::Control(_) => {
                // Checking the stack at every level is costly, so it's
                // checked every STRIDE levels, whose frames fit easily in
                // grow's red zone.
                const STRIDE: u32 = 32;
                b.depth += 1;
                if b.depth.is_multiple_of(STRIDE) {
                    crate::stack::grow(|| self.serialize_slot(b, slot))
                } else {
                    self.serialize_slot(b, slot)
                }
                b.depth -= 1;
            }
            _ => self.serialize_slot(b, slot),
        }
    }

    #[inline(always)]
    fn serialize_slot(&self, b: &mut Builder, slot: u32) {
        match self {
            Any::Int(v) => b.append(&scode::encode_int(v.values[slot as usize])),
            Any::Uint(v) => b.append(&scode::encode_uint(v.values[slot as usize])),
            Any::Float(v) => v.serialize(b, slot),
            Any::Bool(v) => b.append(&scode::encode_bool(v.bits.is_set(slot))),
            Any::Bytes(v) => b.append(v.value(slot)),
            Any::String(v) => b.append(v.table.bytes(slot)),
            Any::Ip(v) => b.append(&scode::encode_ip(&v.values[slot as usize])),
            Any::Net(v) => b.append(&scode::encode_net(&v.values[slot as usize])),
            Any::Uuid(v) => b.append(&scode::encode_uuid(&v.values[slot as usize])),
            Any::TypeValue(v) => v.serialize(b, slot),
            Any::Enum(v) => b.append(&scode::encode_uint(v.uint.values[slot as usize])),
            Any::Null(_) | Any::Missing(_) | Any::None(_) => b.append(&[]),
            Any::Empty(_) => {}
            Any::TypeOnly(v) => v.serialize(),
            Any::Record(v) => v.serialize(b, slot),
            Any::Array(v) => v.serialize(b, slot),
            Any::Set(v) => v.serialize(b, slot),
            Any::Map(v) => v.serialize(b, slot),
            Any::Union(v) => v.serialize(b, slot),
            Any::Dynamic(v) => v.serialize(b, slot),
            Any::Error(v) => v.vals.serialize(b, slot),
            Any::Named(v) => v.any.serialize(b, slot),
            Any::Super(v) => v.serialize(b, slot),
            Any::Option(v) => v.serialize(b, slot),
            Any::Const(v) => v.serialize(b, slot),
            Any::Dict(v) => v.any.serialize(b, u32::from(v.index[slot as usize])),
            Any::View(v) => v.any.serialize(b, v.index[slot as usize]),
            Any::NoRip(v) => v.any.serialize(b, slot),
            Any::Labeled(v) => v.any.as_ref().expect("end of stream").serialize(b, slot),
            Any::Control(v) => v.any.serialize(b, slot),
        }
    }

    /// Returns the Go type name of the vector (e.g., "Int"), for debugging.
    pub fn go_type(&self) -> &'static str {
        match self {
            Any::Int(_) => "Int",
            Any::Uint(_) => "Uint",
            Any::Float(_) => "Float",
            Any::Bool(_) => "Bool",
            Any::Bytes(_) => "Bytes",
            Any::String(_) => "String",
            Any::Ip(_) => "IP",
            Any::Net(_) => "Net",
            Any::Uuid(_) => "UUID",
            Any::TypeValue(_) => "TypeValue",
            Any::Enum(_) => "Enum",
            Any::Null(_) => "Null",
            Any::Missing(_) => "Missing",
            Any::None(_) => "None",
            Any::Empty(_) => "Empty",
            Any::TypeOnly(_) => "TypeOnly",
            Any::Record(_) => "Record",
            Any::Array(_) => "Array",
            Any::Set(_) => "Set",
            Any::Map(_) => "Map",
            Any::Union(_) => "Union",
            Any::Dynamic(_) => "Dynamic",
            Any::Error(_) => "Error",
            Any::Named(_) => "Named",
            Any::Super(_) => "Super",
            Any::Option(_) => "Option",
            Any::Const(_) => "Const",
            Any::Dict(_) => "Dict",
            Any::View(_) => "View",
            Any::NoRip(_) => "NoRip",
            Any::Labeled(_) => "Labeled",
            Any::Control(_) => "Control",
        }
    }

    /// Returns the [`Dynamic`] if the vector is one.
    pub fn as_dynamic(&self) -> Option<&Arc<Dynamic>> {
        match self {
            Any::Dynamic(d) => Some(d),
            _ => None,
        }
    }
}

/// Go's `ValueAt`: the type and body of the value at `slot` in `vec`, built
/// in `b`, which is truncated first.  The body borrows `b`.
///
/// Unlike Go's, it finds the type of a value of a [`Dynamic`] under a view,
/// constant, dict or other wrapper, whose `Type` Go can't give.
pub fn value_at<'a>(b: &'a mut Builder, vec: &Any, slot: u32) -> (Type, &'a [u8]) {
    let typ = type_at(vec, slot);
    b.truncate();
    vec.serialize(b, slot);
    (typ, scode::body(b.bytes()))
}

/// The type of the value at `slot` in `vec`, which may be a [`Dynamic`] or
/// a wrapper of one.
pub fn type_at(mut vec: &Any, mut slot: u32) -> Type {
    loop {
        (vec, slot) = match vec {
            Any::Dynamic(d) => return d.type_of(slot),
            Any::Const(v) => (&v.any, 0),
            Any::Dict(v) => (&v.any, u32::from(v.index[slot as usize])),
            Any::View(v) => (&v.any, v.index[slot as usize]),
            Any::NoRip(v) => (&v.any, slot),
            Any::Labeled(v) => (v.any.as_ref().expect("end of stream"), slot),
            Any::Control(v) => (&v.any, slot),
            _ => return vec.typ(),
        }
    }
}

/// Reports whether `vec` is a [`Dynamic`] or a wrapper of one, whose values
/// have different types (so [`Any::typ`] can't give their type).
pub fn type_at_is_dynamic(mut vec: &Any) -> bool {
    loop {
        vec = match vec {
            Any::Dynamic(_) => return true,
            Any::Const(v) => &v.any,
            Any::Dict(v) => &v.any,
            Any::View(v) => &v.any,
            Any::NoRip(v) => &v.any,
            Any::Labeled(v) => match &v.any {
                Some(a) => a,
                None => return false,
            },
            Any::Control(v) => &v.any,
            _ => return false,
        }
    }
}

/// Returns the value at `slot` in `vec` as a `superdb` value, or the error
/// of [`decode_value`](crate::types::decode_value).
pub fn to_value(vec: &Any, slot: u32) -> superdb::Result<superdb::Value> {
    let mut b = Builder::new();
    let (typ, body) = value_at(&mut b, vec, slot);
    crate::types::decode_value(&typ, body)
}

/// Returns a context to decode the serialized values of `vec` with, which
/// holds the types of their type values.  It has the labels of the types,
/// which serialized type values don't have.
pub fn value_context(vec: &Any) -> superdb::Result<crate::types::Context> {
    let sctx = crate::types::Context::new();
    if superdb::labels_exist() {
        for t in types_in_type_values(vec)? {
            sctx.translate_type(&t)?;
        }
    }
    Ok(sctx)
}

/// Returns the types of the type values in `vec`, which may repeat.
pub(crate) fn types_in_type_values(vec: &Any) -> superdb::Result<Vec<Type>> {
    fn add(out: &mut Vec<Type>, tv: &crate::TypeValue) -> superdb::Result<()> {
        let ids: std::collections::BTreeSet<u32> = tv.ids().iter().copied().collect();
        for id in ids {
            out.push(tv.sctx().lookup_type(id)?);
        }
        Ok(())
    }
    let mut out = Vec::new();
    let mut todo = vec![vec];
    while let Some(vec) = todo.pop() {
        match vec {
            Any::TypeValue(tv) => add(&mut out, tv)?,
            Any::Super(s) => {
                add(&mut out, &s.subtypes)?;
                todo.push(&s.values);
            }
            Any::Record(r) => todo.extend(&r.fields),
            Any::Array(a) => todo.push(&a.values),
            Any::Set(s) => todo.push(&s.values),
            Any::Map(m) => todo.extend([&m.keys, &m.values]),
            Any::Union(u) => todo.extend(&u.dynamic().values),
            Any::Dynamic(d) => todo.extend(&d.values),
            Any::Error(e) => todo.push(&e.vals),
            Any::Named(n) => todo.push(&n.any),
            Any::Option(o) => todo.push(&o.any),
            Any::Const(c) => todo.push(&c.any),
            Any::Dict(d) => todo.push(&d.any),
            Any::View(v) => todo.push(&v.any),
            Any::NoRip(n) => todo.push(&n.any),
            Any::Labeled(l) => todo.extend(&l.any),
            Any::Control(c) => todo.push(&c.any),
            _ => {}
        }
    }
    Ok(out)
}

/// Returns the values of `vec` as `superdb` values, or the error of
/// [`decode_value`](crate::types::decode_value).
pub fn to_values(vec: &Any) -> superdb::Result<Vec<superdb::Value>> {
    let mut b = Builder::new();
    // The context only holds the types of type values decoded, so one
    // serves the whole vector.
    let sctx = value_context(vec)?;
    (0..vec.len())
        .map(|slot| {
            let (typ, body) = value_at(&mut b, vec, slot);
            superdb::Value::decode(&sctx, &typ, body)
        })
        .collect()
}

/// Returns a vector of `values`, which is a [`Dynamic`] if they have more
/// than one type (see [`DynamicValueBuilder`]).  Returns `None` if `values`
/// is empty.
pub fn from_values(sctx: &crate::types::Context, values: &[superdb::Value]) -> Option<Any> {
    if values.is_empty() {
        return None;
    }
    let mut b = DynamicValueBuilder::new();
    for v in values {
        b.write_value(sctx, v);
    }
    Some(b.build(sctx))
}
