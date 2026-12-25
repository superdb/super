//! Building vectors from serialized values.
//!
//! Go source: `vector/valuebuilder.go`.

use std::collections::HashMap;

use crate::bitvec::Bits;
use crate::scode::{self, Iter};
use crate::types::{
    Context, Primitive, Type, TypeView, inner_type, is_unimplemented, union_types, view,
};
use crate::{
    Any, Array, Bool, Bytes, BytesTable, Dynamic, Empty, Enum, Error, Float, Int, Ip, Map, Missing,
    Named, Net, NoneVec, Null, OptionVec, Record, Rle, Set, StringVec, Super, TypeValue, Uint,
    Union, Uuid, bytes_value,
};

/// Builds a vector of one type from the bodies of its values (Go's
/// `ValueBuilder`).
pub trait ValueBuilder: Send {
    /// Appends a value given its body, which must be well-formed (e.g., the
    /// body of a valid `superdb` value).
    ///
    /// # Panics
    ///
    /// May panic if the body is malformed.
    fn write(&mut self, bytes: &[u8]);
    /// Returns the vector of the values written.
    fn build(self: Box<Self>, sctx: &Context) -> Any;
}

/// Builds a vector of values of any types, which is a [`Dynamic`] if they
/// have more than one type (Go's `DynamicValueBuilder`).
#[derive(Default)]
pub struct DynamicValueBuilder {
    tags: Vec<u32>,
    values: Vec<Box<dyn ValueBuilder>>,
    which: HashMap<Type, usize>,
}

impl DynamicValueBuilder {
    /// Go's `NewDynamicValueBuilder`.
    pub fn new() -> DynamicValueBuilder {
        DynamicValueBuilder::default()
    }

    /// Appends the value of type `typ` with body `bytes` (Go's `Write`).
    pub fn write(&mut self, typ: &Type, bytes: &[u8]) {
        let tag = match self.which.get(typ) {
            Some(&tag) => tag,
            None => {
                let tag = self.values.len();
                self.values.push(new_value_builder(typ));
                self.which.insert(typ.clone(), tag);
                tag
            }
        };
        self.tags.push(tag as u32);
        self.values[tag].write(bytes);
    }

    /// Appends a `superdb` value, whose type is translated into `sctx`.
    pub fn write_value(&mut self, sctx: &Context, v: &superdb::Value) {
        if superdb::labels_exist() {
            for t in v.types_in_type_values() {
                // The encoded type values don't have the labels.  Any error
                // comes up again when they're decoded.
                let _ = sctx.translate_type(t);
            }
        }
        self.write(&v.typ(sctx), &crate::types::encode_value(v));
    }

    /// Returns the vector of the values written.
    pub fn build(self, sctx: &Context) -> Any {
        let mut vecs: Vec<Any> = self.values.into_iter().map(|b| b.build(sctx)).collect();
        if vecs.len() == 1 {
            return vecs.pop().unwrap();
        }
        Dynamic::new(self.tags, vecs).into()
    }
}

/// The part of `typ` that keeps [`new_value_builder`] from building
/// vectors of `typ`, if any: the type `any`, which no vector has, or a
/// union member whose type has no values yet (see [`is_unimplemented`]),
/// whose builder turns its values into errors, which the union can't
/// hold.  The builders panic on these, as Go's do, so readers check types
/// with this first.
pub fn unbuildable(typ: &Type) -> Option<Type> {
    fn walk(t: &Type, seen: &mut std::collections::HashSet<u32>) -> Option<Type> {
        match view(t) {
            TypeView::Primitive(Primitive::Any) => return Some(t.clone()),
            TypeView::Primitive(_) | TypeView::Enum(_) | TypeView::Decimal => return None,
            _ if !seen.insert(t.type_id()) => return None,
            _ => {}
        }
        crate::stack::grow(|| match view(t) {
            TypeView::Union(types) => types
                .iter()
                .find(|m| is_unimplemented(m))
                .cloned()
                .or_else(|| types.iter().find_map(|m| walk(m, seen))),
            TypeView::Record(fields) => fields.iter().find_map(|f| walk(&f.ty, seen)),
            TypeView::Map(k, v) => walk(k, seen).or_else(|| walk(v, seen)),
            TypeView::Array(e)
            | TypeView::Set(e)
            | TypeView::Error(e)
            | TypeView::Named(_, e)
            | TypeView::Ref(_, e)
            | TypeView::Super(e)
            | TypeView::Option(e) => walk(e, seen),
            _ => None,
        })
    }
    walk(typ, &mut std::collections::HashSet::new())
}

/// Go's `NewValueBuilder`: a builder of a vector of type `typ`.
///
/// # Panics
///
/// Panics if no vector has type `typ` (e.g., `any`).
pub fn new_value_builder(typ: &Type) -> Box<dyn ValueBuilder> {
    crate::stack::grow(|| {
        let b = new_builder(typ);
        match view(typ) {
            TypeView::Primitive(_) | TypeView::Enum(_) => b,
            // A builder of a complex type writes and builds its values
            // through the builders of its parts, recursively.
            _ => Box::new(Grow(Some(b))),
        }
    })
}

/// A builder whose `write`, `build` and drop, which recurse through the
/// builders of nested types, grow the stack as needed.
struct Grow(Option<Box<dyn ValueBuilder>>);

impl ValueBuilder for Grow {
    fn write(&mut self, bytes: &[u8]) {
        let b = self.0.as_mut().expect("not built");
        crate::stack::grow(|| b.write(bytes))
    }

    fn build(mut self: Box<Self>, sctx: &Context) -> Any {
        let b = self.0.take().expect("not built");
        crate::stack::grow(|| b.build(sctx))
    }
}

impl Drop for Grow {
    fn drop(&mut self) {
        if let Some(b) = self.0.take() {
            crate::stack::grow(|| drop(b))
        }
    }
}

fn new_builder(typ: &Type) -> Box<dyn ValueBuilder> {
    if is_unimplemented(typ) && !matches!(view(typ), TypeView::Named(..)) {
        return Box::new(UnimplementedValueBuilder {
            typ: typ.clone(),
            vals: Vec::new(),
        });
    }
    match view(typ) {
        TypeView::Primitive(p) => {
            use Primitive::*;
            match p {
                Uint8 | Uint16 | Uint32 | Uint64 => Box::new(UintValueBuilder {
                    typ: typ.clone(),
                    values: Vec::new(),
                }),
                Int8 | Int16 | Int32 | Int64 | Duration | Timestamp => Box::new(IntValueBuilder {
                    typ: typ.clone(),
                    values: Vec::new(),
                }),
                Float16 | Float32 | Float64 => Box::new(FloatValueBuilder {
                    typ: typ.clone(),
                    values: Vec::new(),
                }),
                Bool => Box::new(BoolValueBuilder::default()),
                Bytes | String | All => Box::new(BytesStringValueBuilder {
                    typ: typ.clone(),
                    table: BytesTable::new_empty(0),
                }),
                Ip => Box::new(IpValueBuilder::default()),
                Uuid => Box::new(UuidValueBuilder::default()),
                Net => Box::new(NetValueBuilder::default()),
                Type => Box::new(TypeValueValueBuilder {
                    table: BytesTable::new_empty(0),
                }),
                Missing => Box::new(MissingValueBuilder::default()),
                None => Box::new(NoneValueBuilder::default()),
                Null => Box::new(NullValueBuilder::default()),
                _ => panic!("no value builder for type {typ}"),
            }
        }
        TypeView::Record(fields) => Box::new(RecordValueBuilder {
            typ: typ.clone(),
            fields: fields.iter().map(|f| new_value_builder(&f.ty)).collect(),
            len: 0,
        }),
        TypeView::Array(_) | TypeView::Set(_) => Box::new(ArraySetValueBuilder {
            typ: typ.clone(),
            values: new_value_builder(inner_type(typ).unwrap()),
            offsets: vec![0],
        }),
        TypeView::Map(k, v) => Box::new(MapValueBuilder {
            typ: typ.clone(),
            keys: new_value_builder(k),
            values: new_value_builder(v),
            offsets: vec![0],
        }),
        TypeView::Union(types) => Box::new(UnionValueBuilder {
            typ: typ.clone(),
            values: types.iter().map(new_value_builder).collect(),
            rle: (types.len() == 2).then(Rle::new),
            count: 0,
            tags: Vec::new(),
        }),
        TypeView::Super(inner) => Box::new(SuperValueBuilder {
            typ: typ.clone(),
            values: new_value_builder(inner),
            subtypes: Vec::new(),
        }),
        TypeView::Option(inner) => Box::new(OptionValueBuilder {
            typ: typ.clone(),
            values: new_value_builder(inner),
            nones: 0,
            tags: Vec::new(),
        }),
        TypeView::Enum(_) => Box::new(EnumValueBuilder {
            typ: typ.clone(),
            values: Vec::new(),
        }),
        TypeView::Error(inner) => Box::new(ErrorValueBuilder {
            typ: typ.clone(),
            builder: new_value_builder(inner),
        }),
        // A vector of a ref type is a named vector of the ref type (see
        // Named).
        TypeView::Named(..) | TypeView::Ref(..) => Box::new(NamedValueBuilder {
            typ: typ.clone(),
            builder: None,
        }),
        TypeView::Decimal => unreachable!("decimal is unimplemented"),
    }
}

/// Builds vectors of types whose values aren't implemented yet.  An empty
/// vector keeps the type (e.g., for the elements of an empty array of the
/// type) while values are converted to the errors created by
/// [`Context::new_unimplemented`].
struct UnimplementedValueBuilder {
    typ: Type,
    vals: Vec<Vec<u8>>,
}

impl ValueBuilder for UnimplementedValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        self.vals.push(bytes.to_vec());
    }

    fn build(self: Box<Self>, sctx: &Context) -> Any {
        if self.vals.is_empty() {
            return Empty::new(self.typ).into();
        }
        let mut builder: Option<Box<dyn ValueBuilder>> = None;
        for bytes in &self.vals {
            let (typ, body) = sctx.new_unimplemented(&self.typ, bytes);
            builder
                .get_or_insert_with(|| new_value_builder(&typ))
                .write(&body);
        }
        builder.unwrap().build(sctx)
    }
}

/// Builds a named vector (or a vector of a ref type).  The builder of the
/// underlying type is created when the first value is written, since the
/// type may be recursive.
struct NamedValueBuilder {
    typ: Type,
    builder: Option<Box<dyn ValueBuilder>>,
}

impl ValueBuilder for NamedValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        let typ = &self.typ;
        self.builder
            .get_or_insert_with(|| match view(typ) {
                TypeView::Named(_, inner) | TypeView::Ref(_, inner) => new_value_builder(inner),
                _ => unreachable!(),
            })
            .write(bytes);
    }

    fn build(self: Box<Self>, sctx: &Context) -> Any {
        match self.builder {
            None => Empty::new(self.typ).into(),
            Some(b) => Named::new(self.typ, b.build(sctx)).into(),
        }
    }
}

struct RecordValueBuilder {
    typ: Type,
    fields: Vec<Box<dyn ValueBuilder>>,
    len: u32,
}

impl ValueBuilder for RecordValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        self.len += 1;
        let mut it = Iter::new(bytes);
        for f in self.fields.iter_mut() {
            f.write(it.next_body());
        }
    }

    fn build(self: Box<Self>, sctx: &Context) -> Any {
        let fields = self.fields.into_iter().map(|f| f.build(sctx)).collect();
        Record::new(self.typ, fields, self.len).into()
    }
}

struct ErrorValueBuilder {
    typ: Type,
    builder: Box<dyn ValueBuilder>,
}

impl ValueBuilder for ErrorValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        self.builder.write(bytes);
    }

    fn build(self: Box<Self>, sctx: &Context) -> Any {
        Error::new(self.typ, self.builder.build(sctx)).into()
    }
}

struct ArraySetValueBuilder {
    typ: Type,
    values: Box<dyn ValueBuilder>,
    offsets: Vec<u32>,
}

impl ValueBuilder for ArraySetValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        let mut off = *self.offsets.last().unwrap();
        let mut it = Iter::new(bytes);
        while !it.done() {
            self.values.write(it.next_body());
            off += 1;
        }
        self.offsets.push(off);
    }

    fn build(self: Box<Self>, sctx: &Context) -> Any {
        let values = self.values.build(sctx);
        if let TypeView::Array(_) = view(&self.typ) {
            return Array::new(self.typ, self.offsets, values).into();
        }
        Set::new(self.typ, self.offsets, values).into()
    }
}

struct MapValueBuilder {
    typ: Type,
    keys: Box<dyn ValueBuilder>,
    values: Box<dyn ValueBuilder>,
    offsets: Vec<u32>,
}

impl ValueBuilder for MapValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        let mut off = *self.offsets.last().unwrap();
        let mut it = Iter::new(bytes);
        while !it.done() {
            self.keys.write(it.next_body());
            self.values.write(it.next_body());
            off += 1;
        }
        self.offsets.push(off);
    }

    fn build(self: Box<Self>, sctx: &Context) -> Any {
        Map::new(
            self.typ,
            self.offsets,
            self.keys.build(sctx),
            self.values.build(sctx),
        )
        .into()
    }
}

struct UnionValueBuilder {
    typ: Type,
    values: Vec<Box<dyn ValueBuilder>>,
    rle: Option<Rle>,
    count: u32,
    tags: Vec<u32>,
}

impl ValueBuilder for UnionValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        let (tag, body) = scode::untag(bytes);
        if tag >= union_types(&self.typ).len() {
            panic!("union tag {tag} out of range for {}", self.typ);
        }
        self.values[tag].write(body);
        match &mut self.rle {
            Some(rle) => {
                if tag == 0 {
                    rle.touch(self.count);
                }
                self.count += 1;
            }
            None => self.tags.push(tag as u32),
        }
    }

    fn build(self: Box<Self>, sctx: &Context) -> Any {
        let vecs = self.values.into_iter().map(|v| v.build(sctx)).collect();
        match self.rle {
            // The builder's runs cover its values.
            Some(rle) => Union::from_rle(self.typ, rle.end(self.count), vecs)
                .expect("union runs")
                .into(),
            None => Union::new(self.typ, self.tags, vecs).into(),
        }
    }
}

struct SuperValueBuilder {
    typ: Type,
    values: Box<dyn ValueBuilder>,
    subtypes: Vec<Vec<u8>>,
}

impl ValueBuilder for SuperValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        let mut it = Iter::new(bytes);
        self.values.write(it.next_body());
        self.subtypes.push(it.next_body().to_vec());
    }

    fn build(self: Box<Self>, sctx: &Context) -> Any {
        let types: Vec<Type> = self
            .subtypes
            .iter()
            .map(|tv| {
                sctx.lookup_by_value(tv)
                    .unwrap_or_else(|err| panic!("{err}"))
            })
            .collect();
        Super::new(sctx, self.typ, self.values.build(sctx), &types).into()
    }
}

struct OptionValueBuilder {
    typ: Type,
    values: Box<dyn ValueBuilder>,
    nones: u32,
    tags: Vec<u32>,
}

impl ValueBuilder for OptionValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        match scode::decode_option(bytes) {
            None => {
                self.tags.push(crate::types::OPTION_NONE_TAG);
                self.nones += 1;
            }
            Some(body) => {
                self.tags.push(crate::types::OPTION_SOME_TAG);
                self.values.write(body);
            }
        }
    }

    fn build(self: Box<Self>, sctx: &Context) -> Any {
        if self.tags.len() == self.nones as usize {
            return OptionVec::new_none(self.typ, self.nones).into();
        }
        if self.nones == 0 {
            return OptionVec::new_some(self.typ, self.values.build(sctx)).into();
        }
        let some = self.values.build(sctx);
        OptionVec::new(self.typ, self.tags, some, NoneVec::new(self.nones)).into()
    }
}

struct EnumValueBuilder {
    typ: Type,
    values: Vec<u64>,
}

impl ValueBuilder for EnumValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        self.values.push(scode::decode_uint(bytes));
    }

    fn build(self: Box<Self>, _: &Context) -> Any {
        Enum::new(self.typ, self.values).into()
    }
}

struct IntValueBuilder {
    typ: Type,
    values: Vec<i64>,
}

impl ValueBuilder for IntValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        self.values.push(scode::decode_int(bytes));
    }

    fn build(self: Box<Self>, _: &Context) -> Any {
        Int::new(self.typ, self.values).into()
    }
}

struct UintValueBuilder {
    typ: Type,
    values: Vec<u64>,
}

impl ValueBuilder for UintValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        self.values.push(scode::decode_uint(bytes));
    }

    fn build(self: Box<Self>, _: &Context) -> Any {
        Uint::new(self.typ, self.values).into()
    }
}

struct FloatValueBuilder {
    typ: Type,
    values: Vec<f64>,
}

impl ValueBuilder for FloatValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        self.values.push(scode::decode_float(bytes));
    }

    fn build(self: Box<Self>, _: &Context) -> Any {
        Float::new(self.typ, self.values).into()
    }
}

/// Go builds the bits in a roaring bitmap; appending to them is simpler.
#[derive(Default)]
struct BoolValueBuilder {
    bits: Bits,
}

impl ValueBuilder for BoolValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        self.bits.append(scode::decode_bool(bytes));
    }

    fn build(self: Box<Self>, _: &Context) -> Any {
        Bool::new(self.bits).into()
    }
}

struct TypeValueValueBuilder {
    table: BytesTable,
}

impl ValueBuilder for TypeValueValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        self.table.append(bytes);
    }

    fn build(self: Box<Self>, sctx: &Context) -> Any {
        let types: Vec<Type> = (0..self.table.len())
            .map(|i| {
                sctx.lookup_by_value(self.table.bytes(i))
                    .unwrap_or_else(|_| panic!("bad type value"))
            })
            .collect();
        TypeValue::new(sctx, &types).into()
    }
}

struct BytesStringValueBuilder {
    typ: Type,
    table: BytesTable,
}

impl ValueBuilder for BytesStringValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        self.table.append(bytes);
    }

    fn build(self: Box<Self>, _: &Context) -> Any {
        match view(&self.typ) {
            TypeView::Primitive(Primitive::String) => StringVec::new(self.table).into(),
            TypeView::Primitive(Primitive::Bytes | Primitive::All) => Bytes::new(self.table).into(),
            _ => panic!("bytes builder for type {}", self.typ),
        }
    }
}

#[derive(Default)]
struct UuidValueBuilder {
    values: Vec<[u8; 16]>,
}

impl ValueBuilder for UuidValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        self.values.push(scode::decode_uuid(bytes));
    }

    fn build(self: Box<Self>, _: &Context) -> Any {
        Uuid::new(self.values).into()
    }
}

#[derive(Default)]
struct IpValueBuilder {
    values: Vec<scode::Addr>,
}

impl ValueBuilder for IpValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        // The bodies come from valid superdb values today.  Once a BSUP
        // vector loader lands, its super bodies must be validated first.
        let addr = scode::decode_ip(bytes).unwrap_or_else(|err| panic!("{err}"));
        self.values.push(Some(addr));
    }

    fn build(self: Box<Self>, _: &Context) -> Any {
        Ip::new(self.values).into()
    }
}

#[derive(Default)]
struct NetValueBuilder {
    values: Vec<scode::Prefix>,
}

impl ValueBuilder for NetValueBuilder {
    fn write(&mut self, bytes: &[u8]) {
        self.values.push(scode::decode_net(bytes));
    }

    fn build(self: Box<Self>, _: &Context) -> Any {
        Net::new(self.values).into()
    }
}

#[derive(Default)]
struct NullValueBuilder {
    n: u32,
}

impl ValueBuilder for NullValueBuilder {
    fn write(&mut self, _: &[u8]) {
        self.n += 1;
    }

    fn build(self: Box<Self>, _: &Context) -> Any {
        Null::new(self.n).into()
    }
}

#[derive(Default)]
struct MissingValueBuilder {
    len: u32,
}

impl ValueBuilder for MissingValueBuilder {
    fn write(&mut self, _: &[u8]) {
        self.len += 1;
    }

    fn build(self: Box<Self>, _: &Context) -> Any {
        Missing::new(self.len).into()
    }
}

#[derive(Default)]
struct NoneValueBuilder {
    len: u32,
}

impl ValueBuilder for NoneValueBuilder {
    fn write(&mut self, _: &[u8]) {
        self.len += 1;
    }

    fn build(self: Box<Self>, _: &Context) -> Any {
        NoneVec::new(self.len).into()
    }
}

/// Go's `DefuseAny`: the values of a `super(all)` vector as values of their
/// actual types.
pub fn defuse_any(vec: &Super) -> Any {
    let mut builder = DynamicValueBuilder::new();
    let types = &vec.subtypes;
    for slot in 0..vec.values.len() {
        // The values may be a view (e.g., of a picked super vector), so use
        // bytes_value.
        let typ = types.value(slot);
        builder.write(&typ, bytes_value(&vec.values, slot));
    }
    builder.build(types.sctx())
}
