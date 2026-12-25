//! Building vectors by appending vectors (Go's `vector/vbuild`).
//!
//! A [`Builder`] of a type takes vectors of that type, which may be
//! constants, dicts or views, and builds one vector of all their values.  A
//! builder of a primitive type keeps a constant while its vectors are
//! constants of one value and a dict while they're constants and dicts of
//! no more than 256 values, as Go's does, so the BSUP column writer can
//! encode them as such.  [`DynamicBuilder`] builds a [`Dynamic`] of vectors
//! of any types, with a builder for each type.

// Types are hash keys here as in Go: a type's hash and equality depend
// only on its immutable identity, not on the caches inside it.
#![allow(clippy::mutable_key_type)]

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::Hash;

use crate::bitvec::Bits;
use crate::scode::{Addr, Prefix};
use crate::types::{
    Context, OPTION_NONE_TAG, OPTION_SOME_TAG, Primitive, Type, TypeView, inner_type,
    is_unimplemented, view,
};
use crate::{
    Any, Array, Bool, Bytes, BytesTable, Const, Dict, Dynamic, Empty, Enum, Error, Float, Int, Ip,
    Map, Missing, Named, Net, NoneVec, Null, OptionVec, Record, Set, StringVec, Super, TypeOnly,
    TypeValue, Uint, Union, Uuid, pick, push_view_or_const,
};

/// The most values a dict may have, as each is indexed by a byte.
const MAX_DICT: usize = 256;

/// Go's `vbuild.Builder`: appends vectors of one type and builds a vector
/// of their values.
pub trait Builder: Send {
    /// Appends the values of `vec`.
    fn write(&mut self, vec: &Any);
    /// Returns a vector of the values written, after which the builder
    /// mustn't be used.
    fn build(&mut self) -> Any;
}

/// Go's `vbuild.New`: a builder of vectors of type `typ`.
pub fn new(typ: &Type) -> Box<dyn Builder> {
    crate::stack::grow(|| {
        Box::new(TypedBuilder {
            typ: typ.clone(),
            builder: new_builder(typ),
            len: 0,
            type_only: false,
        })
    })
}

/// A builder that builds a [`TypeOnly`] vector if any of the vectors
/// written is one, as when an operator makes the types of values the same
/// whose data the query doesn't need, so a scan didn't load it.
struct TypedBuilder {
    typ: Type,
    builder: Box<dyn Builder>,
    len: u32,
    type_only: bool,
}

impl Builder for TypedBuilder {
    fn write(&mut self, vec: &Any) {
        self.len += vec.len();
        let plain = match vec {
            Any::NoRip(r) => &r.any,
            _ => vec,
        };
        self.type_only |= matches!(plain, Any::TypeOnly(_)) && !plain.is_empty();
        if !self.type_only {
            self.builder.write(vec);
        }
    }

    fn build(&mut self) -> Any {
        if self.type_only {
            return TypeOnly::new(self.typ.clone(), self.len).into();
        }
        self.builder.build()
    }
}

impl Drop for TypedBuilder {
    fn drop(&mut self) {
        // Every nested builder is one of these, so this guards them all.
        crate::stack::drop_parts(|| {
            std::mem::replace(&mut self.builder, Box::new(EmptyBuilder(self.typ.clone())))
        });
    }
}

fn new_builder(typ: &Type) -> Box<dyn Builder> {
    if is_unimplemented(typ) && !matches!(view(typ), TypeView::Named(..)) {
        // Values of these types are errors (see Go's
        // super.Context.NewUnimplemented), so their vectors are empty.
        return Box::new(EmptyBuilder(typ.clone()));
    }
    use Primitive as P;
    match view(typ) {
        TypeView::Primitive(p) => match p {
            P::Uint8 | P::Uint16 | P::Uint32 | P::Uint64 => {
                let t = typ.clone();
                generic(
                    |v| match v {
                        Any::Uint(u) => Cow::Borrowed(&u.values[..]),
                        _ => panic!("vbuild: not a uint vector: {}", v.go_type()),
                    },
                    move |vals| Uint::new(t.clone(), vals).into(),
                )
            }
            P::Int8 | P::Int16 | P::Int32 | P::Int64 | P::Duration | P::Timestamp => {
                let t = typ.clone();
                generic(
                    |v| match v {
                        Any::Int(i) => Cow::Borrowed(&i.values[..]),
                        _ => panic!("vbuild: not an int vector: {}", v.go_type()),
                    },
                    move |vals| Int::new(t.clone(), vals).into(),
                )
            }
            P::Float16 | P::Float32 | P::Float64 => {
                let t = typ.clone();
                // Floats are keyed by FloatKey: by their bits, with each NaN a
                // key of its own (so a dict of NaNs gets a value for each),
                // as Go's map[float64] keys them, except that -0 and 0 are
                // different keys, which Go's are not.
                generic(
                    |v| match v {
                        Any::Float(f) => {
                            Cow::Owned(f.values.iter().map(|&x| FloatKey(x)).collect())
                        }
                        _ => panic!("vbuild: not a float vector: {}", v.go_type()),
                    },
                    move |vals: Vec<FloatKey>| {
                        Float::new(t.clone(), vals.into_iter().map(|k| k.0).collect()).into()
                    },
                )
            }
            P::Bool => Box::new(BoolBuilder::default()),
            P::String | P::Bytes => Box::new(BytesBuilder::new(p)),
            P::Uuid => generic(
                |v| match v {
                    Any::Uuid(u) => Cow::Borrowed(&u.values[..]),
                    _ => panic!("vbuild: not a uuid vector: {}", v.go_type()),
                },
                |vals| Uuid::new(vals).into(),
            ),
            P::Ip => generic(
                |v| match v {
                    Any::Ip(ip) => Cow::Borrowed(&ip.values[..]),
                    _ => panic!("vbuild: not an ip vector: {}", v.go_type()),
                },
                |vals: Vec<Addr>| Ip::new(vals).into(),
            ),
            P::Net => generic(
                |v| match v {
                    Any::Net(n) => Cow::Borrowed(&n.values[..]),
                    _ => panic!("vbuild: not a net vector: {}", v.go_type()),
                },
                |vals: Vec<Prefix>| Net::new(vals).into(),
            ),
            // Type values are built as types, which a vector of its own
            // context holds, since the vectors written may be of
            // different contexts.
            P::Type => generic(
                |v| match v {
                    Any::TypeValue(t) => Cow::Owned(t.types()),
                    _ => panic!("vbuild: not a type value vector: {}", v.go_type()),
                },
                |vals: Vec<Type>| TypeValue::new(&Context::new(), &vals).into(),
            ),
            P::Null => Box::new(CountBuilder(0, |n| Null::new(n).into())),
            P::Missing => Box::new(CountBuilder(0, |n| Missing::new(n).into())),
            P::None => Box::new(CountBuilder(0, |n| NoneVec::new(n).into())),
            _ => panic!("vbuild: no builder for type {typ}"),
        },
        TypeView::Record(fields) => Box::new(RecordBuilder {
            typ: typ.clone(),
            fields: fields.iter().map(|f| new(&f.ty)).collect(),
            len: 0,
        }),
        TypeView::Array(_) | TypeView::Set(_) => Box::new(ArraySetBuilder {
            typ: typ.clone(),
            inner: new(inner_type(typ).expect("array or set")),
            offsets: vec![0],
            len: 0,
        }),
        TypeView::Map(k, v) => Box::new(MapBuilder {
            typ: typ.clone(),
            keys: new(k),
            vals: new(v),
            offsets: vec![0],
            len: 0,
        }),
        TypeView::Union(types) => Box::new(UnionBuilder {
            typ: typ.clone(),
            values: types.iter().map(new).collect(),
            rle_or_tags: None,
        }),
        TypeView::Enum(_) => Box::new(EnumBuilder {
            typ: typ.clone(),
            uint: new(&Type::UINT64),
        }),
        TypeView::Error(inner) => Box::new(ErrorBuilder {
            typ: typ.clone(),
            vals: new(inner),
        }),
        // Go's namedBuilder and refBuilder: a ref vector is a Named.
        TypeView::Named(_, inner) | TypeView::Ref(_, inner) => Box::new(NamedBuilder {
            typ: typ.clone(),
            inner: inner.clone(),
            vals: None,
        }),
        TypeView::Super(inner) => Box::new(SuperBuilder {
            typ: typ.clone(),
            vals: if typ.is_super_all() {
                // Go's anyBuilder: the values are the tagged bodies.
                Box::new(BytesBuilder::new(P::Bytes))
            } else {
                new(inner)
            },
            subtypes: Vec::new(),
            sctx: None,
        }),
        TypeView::Option(inner) => Box::new(OptionBuilder {
            typ: typ.clone(),
            values: new(inner),
            tags: Vec::new(),
            nones: 0,
        }),
        TypeView::Decimal => Box::new(EmptyBuilder(typ.clone())),
    }
}

/// `vec` without wrappers that a builder of a complex type can't take:
/// views, constants and dicts of complex values are pushed down into their
/// parts (Go's builders get views pushed down by `PushViewOrConst` or by
/// `Pick`), and no-rip wrappers are removed.
fn push_down(vec: &Any) -> Any {
    let mut vec = vec.clone();
    loop {
        let next = match &vec {
            Any::NoRip(r) => r.any.clone(),
            Any::View(v) if pushes_view(&v.any) => push_view_or_const(&vec),
            Any::View(v) => pick(&v.any, &v.index),
            // push_view_or_const leaves a constant option as it is (Go's
            // option builder would panic on it), so it's picked below.
            Any::Const(c) if pushes_view(&c.any) && !matches!(c.any, Any::Option(_)) => {
                push_view_or_const(&vec)
            }
            Any::Const(c) => pick(&c.any, &vec![0; c.len as usize]),
            Any::Dict(d) => {
                let index: Vec<u32> = d.index.iter().map(|&i| u32::from(i)).collect();
                pick(&d.any, &index)
            }
            _ => return vec,
        };
        // A view of an enum (or a primitive) stays a view.
        if let Any::View(v) = &next
            && !pushes_view(&v.any)
            && !matches!(
                v.any,
                Any::NoRip(_) | Any::View(_) | Any::Const(_) | Any::Dict(_)
            )
            && !matches!(
                v.any,
                Any::Union(_) | Any::Named(_) | Any::Error(_) | Any::Dynamic(_)
            )
        {
            return next;
        }
        vec = next;
    }
}

/// Reports whether `push_view_or_const` pushes a view of `vec` down.
fn pushes_view(vec: &Any) -> bool {
    matches!(
        vec,
        Any::Record(_) | Any::Array(_) | Any::Set(_) | Any::Map(_) | Any::Super(_) | Any::Option(_)
    )
}

/// The values of a primitive vector, which may be a constant, dict or view
/// of one (Go's `genericFlatWriter.Write`).
fn flat_values<'a, E: Clone>(vec: &'a Any, values_of: ValuesOf<E>) -> Cow<'a, [E]> {
    match vec {
        Any::Const(c) => {
            let v = flat_values(&c.any, values_of);
            Cow::Owned(vec![v[0].clone(); c.len as usize])
        }
        Any::Dict(d) => {
            let v = flat_values(&d.any, values_of);
            Cow::Owned(d.index.iter().map(|&i| v[usize::from(i)].clone()).collect())
        }
        Any::View(w) => {
            let v = flat_values(&w.any, values_of);
            Cow::Owned(w.index.iter().map(|&i| v[i as usize].clone()).collect())
        }
        Any::NoRip(r) => flat_values(&r.any, values_of),
        _ => values_of(vec),
    }
}

/// The values of a plain vector of a primitive type.
type ValuesOf<E> = for<'a> fn(&'a Any) -> Cow<'a, [E]>;

/// A float as a key of a dict or the value of a constant, for vbuild's
/// writers and the BSUP column encoder: keys are equal when their bits
/// are and neither is a NaN.  So every NaN is a key of its own, as in
/// Go's `map[float64]`, but 0 and -0 are different keys, which Go's are
/// not, so Go turns a -0 that shares a constant or dict with 0 into 0
/// (port/DIVERGENCES.md, "vbuild and BSUP: -0 becomes 0").
#[derive(Clone, Copy, Debug)]
pub(crate) struct FloatKey(pub(crate) f64);

impl PartialEq for FloatKey {
    fn eq(&self, other: &FloatKey) -> bool {
        !self.0.is_nan() && self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for FloatKey {}

impl Hash for FloatKey {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        // A NaN is equal to nothing, so its hash doesn't matter.
        self.0.to_bits().hash(h)
    }
}

fn generic<E: Clone + Eq + Hash + Send + 'static>(
    values_of: ValuesOf<E>,
    build: impl Fn(Vec<E>) -> Any + Send + 'static,
) -> Box<dyn Builder> {
    Box::new(GenericBuilder {
        state: None,
        values_of,
        build: Box::new(build),
    })
}

/// Go's `genericBuilder`, whose writer is a constant until a vector isn't
/// a constant of the same value, then a dict until a vector isn't a
/// constant or dict or the dict is full, then flat.
struct GenericBuilder<E: Clone> {
    state: Option<Generic<E>>,
    values_of: ValuesOf<E>,
    build: Box<dyn Fn(Vec<E>) -> Any + Send>,
}

enum Generic<E> {
    Const {
        val: Option<E>,
        len: u32,
    },
    Dict {
        dict: HashMap<E, u8>,
        vals: Vec<E>,
        counts: Vec<u32>,
        index: Vec<u8>,
    },
    Flat(Vec<E>),
}

impl<E: Clone + Eq + Hash + Send> Builder for GenericBuilder<E> {
    fn write(&mut self, vec: &Any) {
        if vec.is_empty() {
            return;
        }
        let state = self
            .state
            .take()
            .unwrap_or(Generic::Const { val: None, len: 0 });
        self.state = Some(self.write_state(state, vec));
    }

    fn build(&mut self) -> Any {
        let state = self.state.take().unwrap_or(Generic::Flat(Vec::new()));
        self.build_state(state)
    }
}

impl<E: Clone + Eq + Hash + Send> GenericBuilder<E> {
    fn write_state(&self, state: Generic<E>, vec: &Any) -> Generic<E> {
        let vals_of = self.values_of;
        match state {
            Generic::Const { mut val, len } => {
                if let Any::Const(c) = vec {
                    let v = flat_values(&c.any, vals_of)[0].clone();
                    if val.is_none() {
                        val = Some(v.clone());
                    }
                    if val.as_ref() == Some(&v) {
                        return Generic::Const {
                            val,
                            len: len + c.len,
                        };
                    }
                }
                let mut next = Generic::Dict {
                    dict: HashMap::new(),
                    vals: Vec::new(),
                    counts: Vec::new(),
                    index: Vec::new(),
                };
                if len > 0 {
                    let built = self.build_state(Generic::Const { val, len });
                    next = self.write_state(next, &built);
                }
                self.write_state(next, vec)
            }
            Generic::Dict {
                mut dict,
                mut vals,
                mut counts,
                mut index,
            } => {
                let mut entry = |dict: &mut HashMap<E, u8>, v: &E, count: u32| -> Option<u8> {
                    let idx = match dict.get(v) {
                        Some(&idx) => idx,
                        None => {
                            if counts.len() >= MAX_DICT {
                                return None;
                            }
                            let idx = counts.len() as u8;
                            dict.insert(v.clone(), idx);
                            vals.push(v.clone());
                            counts.push(0);
                            idx
                        }
                    };
                    counts[usize::from(idx)] += count;
                    Some(idx)
                };
                match vec {
                    Any::Const(c) => {
                        let v = flat_values(&c.any, vals_of)[0].clone();
                        if let Some(idx) = entry(&mut dict, &v, c.len) {
                            index.resize(index.len() + c.len as usize, idx);
                            return Generic::Dict {
                                dict,
                                vals,
                                counts,
                                index,
                            };
                        }
                    }
                    Any::Dict(d) => {
                        let dvals = flat_values(&d.any, vals_of);
                        let mut remap = Vec::with_capacity(dvals.len());
                        let mut ok = true;
                        for (i, v) in dvals.iter().enumerate() {
                            match entry(&mut dict, v, d.counts[i]) {
                                Some(idx) => remap.push(idx),
                                None => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if ok {
                            index.extend(d.index.iter().map(|&i| remap[usize::from(i)]));
                            return Generic::Dict {
                                dict,
                                vals,
                                counts,
                                index,
                            };
                        }
                    }
                    _ => {}
                }
                let mut next = Generic::Flat(Vec::new());
                if !index.is_empty() {
                    let built = self.build_state(Generic::Dict {
                        dict,
                        vals,
                        counts,
                        index,
                    });
                    next = self.write_state(next, &built);
                }
                self.write_state(next, vec)
            }
            Generic::Flat(mut out) => {
                match vec {
                    Any::Const(c) => {
                        let v = flat_values(&c.any, vals_of)[0].clone();
                        out.resize(out.len() + c.len as usize, v);
                    }
                    _ => out.extend_from_slice(&flat_values(vec, vals_of)),
                }
                Generic::Flat(out)
            }
        }
    }

    fn build_state(&self, state: Generic<E>) -> Any {
        match state {
            Generic::Const { val, len } => {
                let val = val.expect("a constant has a value");
                Const::new((self.build)(vec![val]), len).into()
            }
            Generic::Dict {
                vals,
                counts,
                index,
                ..
            } => Dict::new((self.build)(vals), index, counts).into(),
            Generic::Flat(vals) => (self.build)(vals),
        }
    }
}

/// The bytes table of a string or bytes vector (Go's `bytesTableOf`).
fn bytes_table_of(vec: &Any) -> Cow<'_, BytesTable> {
    match vec {
        Any::String(s) => Cow::Borrowed(s.table()),
        Any::Bytes(b) => Cow::Borrowed(b.table()),
        Any::Empty(_) => Cow::Owned(BytesTable::new_empty(0)),
        _ => panic!("vbuild: not a bytes or string vector: {}", vec.go_type()),
    }
}

/// Go's `bytesBuilder`, whose writers are those of `genericBuilder` for
/// strings and bytes.
struct BytesBuilder {
    prim: Primitive,
    state: Bytesish,
}

enum Bytesish {
    Const {
        val: Option<Vec<u8>>,
        len: u32,
    },
    Dict {
        dict: HashMap<Vec<u8>, u8>,
        table: BytesTable,
        counts: Vec<u32>,
        index: Vec<u8>,
    },
    Flat(BytesTable),
}

impl Builder for BytesBuilder {
    fn write(&mut self, vec: &Any) {
        if vec.is_empty() {
            return;
        }
        let state = std::mem::replace(&mut self.state, Bytesish::Flat(BytesTable::new_empty(0)));
        self.state = self.write_state(state, vec);
    }

    fn build(&mut self) -> Any {
        let state = std::mem::replace(&mut self.state, Bytesish::Flat(BytesTable::new_empty(0)));
        // With nothing written, this is Go's bytesConstWriter.Build of no
        // value: a constant of no values whose value is empty.
        self.build_state(state)
    }
}

impl BytesBuilder {
    fn new(prim: Primitive) -> BytesBuilder {
        BytesBuilder {
            prim,
            state: Bytesish::Const { val: None, len: 0 },
        }
    }

    fn vector(&self, table: BytesTable) -> Any {
        match self.prim {
            Primitive::String => StringVec::new(table).into(),
            _ => Bytes::new(table).into(),
        }
    }

    fn write_state(&self, state: Bytesish, vec: &Any) -> Bytesish {
        match state {
            Bytesish::Const { mut val, len } => {
                if let Any::Const(c) = vec {
                    let t = bytes_table_of_any(&c.any);
                    let v = t.bytes(0);
                    if val.is_none() {
                        val = Some(v.to_vec());
                    }
                    if val.as_deref() == Some(v) {
                        return Bytesish::Const {
                            val,
                            len: len + c.len,
                        };
                    }
                }
                let mut next = Bytesish::Dict {
                    dict: HashMap::new(),
                    table: BytesTable::new_empty(0),
                    counts: Vec::new(),
                    index: Vec::new(),
                };
                if len > 0 {
                    let built = self.build_state(Bytesish::Const { val, len });
                    next = self.write_state(next, &built);
                }
                self.write_state(next, vec)
            }
            Bytesish::Dict {
                mut dict,
                mut table,
                mut counts,
                mut index,
            } => {
                let mut entry = |dict: &mut HashMap<Vec<u8>, u8>, v: &[u8], count: u32| {
                    let idx = match dict.get(v) {
                        Some(&idx) => idx,
                        None => {
                            if counts.len() >= MAX_DICT {
                                return None;
                            }
                            let idx = counts.len() as u8;
                            dict.insert(v.to_vec(), idx);
                            table.append(v);
                            counts.push(0);
                            idx
                        }
                    };
                    counts[usize::from(idx)] += count;
                    Some(idx)
                };
                match vec {
                    Any::Const(c) => {
                        let t = bytes_table_of_any(&c.any);
                        if let Some(idx) = entry(&mut dict, t.bytes(0), c.len) {
                            index.resize(index.len() + c.len as usize, idx);
                            return Bytesish::Dict {
                                dict,
                                table,
                                counts,
                                index,
                            };
                        }
                    }
                    Any::Dict(d) => {
                        let t = bytes_table_of_any(&d.any);
                        let mut remap = Vec::with_capacity(t.len() as usize);
                        let mut ok = true;
                        for i in 0..t.len() {
                            match entry(&mut dict, t.bytes(i), d.counts[i as usize]) {
                                Some(idx) => remap.push(idx),
                                None => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if ok {
                            index.extend(d.index.iter().map(|&i| remap[usize::from(i)]));
                            return Bytesish::Dict {
                                dict,
                                table,
                                counts,
                                index,
                            };
                        }
                    }
                    _ => {}
                }
                let mut next = Bytesish::Flat(BytesTable::new_empty(0));
                if !index.is_empty() {
                    let built = self.build_state(Bytesish::Dict {
                        dict,
                        table,
                        counts,
                        index,
                    });
                    next = self.write_state(next, &built);
                }
                self.write_state(next, vec)
            }
            Bytesish::Flat(mut out) => {
                append_bytes(&mut out, vec);
                Bytesish::Flat(out)
            }
        }
    }

    fn build_state(&self, state: Bytesish) -> Any {
        match state {
            Bytesish::Const { val, len } => {
                let mut table = BytesTable::new_empty(0);
                table.append(val.as_deref().unwrap_or_default());
                Const::new(self.vector(table), len).into()
            }
            Bytesish::Dict {
                table,
                counts,
                index,
                ..
            } => Dict::new(self.vector(table), index, counts).into(),
            Bytesish::Flat(table) => self.vector(table),
        }
    }
}

/// Appends the values of `vec`, a string or bytes vector or a constant,
/// dict or view of one, to `out` (Go's `bytesFlatWriter.Write`).
fn append_bytes(out: &mut BytesTable, vec: &Any) {
    match vec {
        Any::View(v) => {
            let t = bytes_table_of_any(&v.any);
            for &slot in &v.index {
                out.append(t.bytes(slot));
            }
        }
        Any::Const(c) => {
            let t = bytes_table_of_any(&c.any);
            let b = t.bytes(0);
            for _ in 0..c.len {
                out.append(b);
            }
        }
        Any::Dict(d) => {
            let t = bytes_table_of_any(&d.any);
            for &slot in &d.index {
                out.append(t.bytes(u32::from(slot)));
            }
        }
        Any::NoRip(r) => append_bytes(out, &r.any),
        _ => {
            let t = bytes_table_of(vec);
            let (offsets, bytes) = t.slices();
            out.extend(offsets, bytes);
        }
    }
}

/// The bytes table of a vector under a constant, dict or view, which may
/// itself be wrapped.
fn bytes_table_of_any(vec: &Any) -> Cow<'_, BytesTable> {
    match vec {
        Any::String(_) | Any::Bytes(_) | Any::Empty(_) => bytes_table_of(vec),
        _ => {
            let mut t = BytesTable::new_empty(0);
            append_bytes(&mut t, vec);
            Cow::Owned(t)
        }
    }
}

/// Go's `boolBuilder`.
#[derive(Default)]
struct BoolBuilder {
    bits: Bits,
}

impl Builder for BoolBuilder {
    fn write(&mut self, vec: &Any) {
        if vec.is_empty() {
            return;
        }
        for slot in 0..vec.len() {
            self.bits.append(crate::bool_value(vec, slot));
        }
    }

    fn build(&mut self) -> Any {
        Bool::new(std::mem::take(&mut self.bits)).into()
    }
}

/// Go's `nullBuilder`, `missingBuilder` and `noneBuilder`.
struct CountBuilder(u32, fn(u32) -> Any);

impl Builder for CountBuilder {
    fn write(&mut self, vec: &Any) {
        self.0 += vec.len();
    }

    fn build(&mut self) -> Any {
        (self.1)(self.0)
    }
}

/// Go's `emptyBuilder`.
struct EmptyBuilder(Type);

impl Builder for EmptyBuilder {
    fn write(&mut self, vec: &Any) {
        if !vec.is_empty() {
            panic!("vbuild: values of type {}", self.0);
        }
    }

    fn build(&mut self) -> Any {
        Empty::new(self.0.clone()).into()
    }
}

/// Go's `recordBuilder`.
struct RecordBuilder {
    typ: Type,
    fields: Vec<Box<dyn Builder>>,
    len: u32,
}

impl Builder for RecordBuilder {
    fn write(&mut self, vec: &Any) {
        let n = vec.len();
        if n == 0 {
            return;
        }
        let Any::Record(rec) = push_down(vec) else {
            panic!("vbuild: not a record vector: {}", vec.go_type());
        };
        for (b, f) in self.fields.iter_mut().zip(&rec.fields) {
            crate::stack::grow(|| b.write(f));
        }
        self.len += n;
    }

    fn build(&mut self) -> Any {
        let fields = self
            .fields
            .iter_mut()
            .map(|b| crate::stack::grow(|| b.build()))
            .collect();
        Record::new(self.typ.clone(), fields, self.len).into()
    }
}

/// Go's `arraySetBuilder`.
struct ArraySetBuilder {
    typ: Type,
    inner: Box<dyn Builder>,
    offsets: Vec<u32>,
    len: u32,
}

impl Builder for ArraySetBuilder {
    fn write(&mut self, vec: &Any) {
        let n = vec.len();
        if n == 0 {
            return;
        }
        let vec = push_down(vec);
        let (values, offsets) = match &vec {
            Any::Array(a) => (&a.values, &a.offsets),
            Any::Set(s) => (&s.values, &s.offsets),
            _ => panic!("vbuild: not an array or set vector: {}", vec.go_type()),
        };
        let values = span(values, offsets, n);
        crate::stack::grow(|| self.inner.write(&values));
        for i in 0..n as usize {
            self.len += offsets[i + 1] - offsets[i];
            self.offsets.push(self.len);
        }
    }

    fn build(&mut self) -> Any {
        let vec = crate::stack::grow(|| self.inner.build());
        let offsets = std::mem::take(&mut self.offsets);
        match view(&self.typ) {
            TypeView::Array(_) => Array::new(self.typ.clone(), offsets, vec).into(),
            _ => Set::new(self.typ.clone(), offsets, vec).into(),
        }
    }
}

/// The inner values of the `n` lists whose offsets are `offsets`, which
/// (unlike Go's) needn't start at zero or end at the end of `values`.
fn span(values: &Any, offsets: &[u32], n: u32) -> Any {
    let (first, last) = (offsets[0], offsets[n as usize]);
    if first == 0 && last == values.len() {
        return values.clone();
    }
    pick(values, &(first..last).collect::<Vec<u32>>())
}

/// Go's `mapBuilder`.
struct MapBuilder {
    typ: Type,
    keys: Box<dyn Builder>,
    vals: Box<dyn Builder>,
    offsets: Vec<u32>,
    len: u32,
}

impl Builder for MapBuilder {
    fn write(&mut self, vec: &Any) {
        let n = vec.len();
        if n == 0 {
            return;
        }
        let Any::Map(m) = push_down(vec) else {
            panic!("vbuild: not a map vector: {}", vec.go_type());
        };
        let (keys, vals) = (span(&m.keys, &m.offsets, n), span(&m.values, &m.offsets, n));
        crate::stack::grow(|| {
            self.keys.write(&keys);
            self.vals.write(&vals);
        });
        for i in 0..n as usize {
            self.len += m.offsets[i + 1] - m.offsets[i];
            self.offsets.push(self.len);
        }
    }

    fn build(&mut self) -> Any {
        let (keys, vals) = crate::stack::grow(|| (self.keys.build(), self.vals.build()));
        Map::new(
            self.typ.clone(),
            std::mem::take(&mut self.offsets),
            keys,
            vals,
        )
        .into()
    }
}

/// Go's `unionBuilder`, which puts the vectors of the union in the order
/// of its types.  The tags of a union of two types are run lengths.
struct UnionBuilder {
    typ: Type,
    values: Vec<Box<dyn Builder>>,
    rle_or_tags: Option<Vec<u32>>,
}

impl Builder for UnionBuilder {
    fn write(&mut self, vec: &Any) {
        if vec.is_empty() {
            return;
        }
        let Any::Union(union) = push_down(vec) else {
            panic!("vbuild: not a union vector: {}", vec.go_type());
        };
        let vecs: Vec<Option<Any>>;
        if self.values.len() == 2 {
            let mut rle = union.tags_rle();
            if rle.is_empty() {
                // The tags are all 0.
                rle = vec![0, union.len()];
            }
            let (v, rle) = reorder_rle(&union, rle);
            vecs = v;
            let a = self.rle_or_tags.take();
            self.rle_or_tags = Some(concat_rles(a, rle));
        } else {
            let (v, tags) = reorder(&union);
            vecs = v;
            self.rle_or_tags.get_or_insert_with(Vec::new).extend(tags);
        }
        for (k, v) in vecs.iter().enumerate() {
            if let Some(v) = v
                && !v.is_empty()
            {
                crate::stack::grow(|| self.values[k].write(v));
            }
        }
    }

    fn build(&mut self) -> Any {
        let vals: Vec<Any> = self
            .values
            .iter_mut()
            .map(|b| crate::stack::grow(|| b.build()))
            .collect();
        let tags = self.rle_or_tags.take().unwrap_or_default();
        if self.values.len() == 2 {
            Union::from_rle(self.typ.clone(), tags, vals)
                .expect("vbuild: union runs")
                .into()
        } else {
            Union::new(self.typ.clone(), tags, vals).into()
        }
    }
}

/// Go's `concatRLEs`: the runs of `a` followed by those of `b`.
fn concat_rles(a: Option<Vec<u32>>, mut b: Vec<u32>) -> Vec<u32> {
    let Some(a) = a else {
        return b;
    };
    let mut runs_a = a.len();
    let mut first_a = 1;
    if a[0] == 0 {
        first_a = 0;
        runs_a -= 1;
    }
    let mut last_a = first_a;
    if runs_a % 2 == 0 {
        last_a = 1 - first_a;
    }
    let mut first_b = 1;
    if b[0] == 0 {
        first_b = 0;
        b.remove(0);
    }
    let mut out = a;
    if last_a == first_b {
        // Merge the last run of a with the first of b.
        *out.last_mut().expect("runs") += b[0];
        out.extend_from_slice(&b[1..]);
        return out;
    }
    out.extend(b);
    out
}

/// Go's `reorderRLE`: the vectors of `union` in the order of its types,
/// and the run lengths of its tags in that order.
fn reorder_rle(union: &Union, mut rle: Vec<u32>) -> (Vec<Option<Any>>, Vec<u32>) {
    let vecs: Vec<Option<Any>> = union.values().iter().cloned().map(Some).collect();
    if canon_order(union) {
        return (vecs, rle);
    }
    if rle[0] == 0 {
        rle.remove(0);
    } else {
        rle.insert(0, 0);
    }
    (vec![vecs[1].clone(), vecs[0].clone()], rle)
}

/// Go's `reorder`: the vectors of `union` in the order of its types, and
/// its tags in that order.
fn reorder(union: &Union) -> (Vec<Option<Any>>, Vec<u32>) {
    let values = union.values();
    if canon_order(union) {
        return (
            values.iter().cloned().map(Some).collect(),
            union.tags().to_vec(),
        );
    }
    let tagmap: Vec<u32> = union.type_tags().iter().map(|&t| t as u32).collect();
    let tags = union.tags().iter().map(|&t| tagmap[t as usize]).collect();
    let mut vals = vec![None; crate::types::union_types(&union.typ).len()];
    for (in_tag, v) in values.iter().enumerate() {
        vals[tagmap[in_tag] as usize] = Some(v.clone());
    }
    (vals, tags)
}

/// Go's `canonOrder`: true if the vectors of `union` are in the order of
/// its types.
fn canon_order(union: &Union) -> bool {
    union.type_tags().iter().enumerate().all(|(i, &t)| i == t)
}

/// Go's `enumBuilder`.
struct EnumBuilder {
    typ: Type,
    uint: Box<dyn Builder>,
}

impl Builder for EnumBuilder {
    fn write(&mut self, vec: &Any) {
        if vec.is_empty() {
            return;
        }
        let vals = match push_down(vec) {
            Any::Enum(e) => Any::from(e.uint.clone()),
            Any::View(v) => match &v.any {
                Any::Enum(e) => pick(&Any::from(e.uint.clone()), &v.index),
                _ => panic!("vbuild: not an enum vector: {}", vec.go_type()),
            },
            _ => panic!("vbuild: not an enum vector: {}", vec.go_type()),
        };
        self.uint.write(&vals);
    }

    fn build(&mut self) -> Any {
        let built = self.uint.build();
        let vals = flat_values(&built, |v| match v {
            Any::Uint(u) => Cow::Borrowed(&u.values[..]),
            _ => panic!("vbuild: not a uint vector: {}", v.go_type()),
        })
        .into_owned();
        Enum::new(self.typ.clone(), vals).into()
    }
}

/// Go's `errorBuilder`.
struct ErrorBuilder {
    typ: Type,
    vals: Box<dyn Builder>,
}

impl Builder for ErrorBuilder {
    fn write(&mut self, vec: &Any) {
        if vec.is_empty() {
            return;
        }
        let Any::Error(e) = push_down(vec) else {
            panic!("vbuild: not an error vector: {}", vec.go_type());
        };
        crate::stack::grow(|| self.vals.write(&e.vals));
    }

    fn build(&mut self) -> Any {
        let vals = crate::stack::grow(|| self.vals.build());
        Error::new(self.typ.clone(), vals).into()
    }
}

/// Go's `namedBuilder` and `refBuilder`, which make the builder of the
/// underlying type when the first values are written (so a recursive type
/// doesn't recurse forever).
struct NamedBuilder {
    typ: Type,
    inner: Type,
    vals: Option<Box<dyn Builder>>,
}

impl Builder for NamedBuilder {
    fn write(&mut self, vec: &Any) {
        if vec.is_empty() {
            return;
        }
        let Any::Named(n) = push_down(vec) else {
            panic!("vbuild: not a named vector: {}", vec.go_type());
        };
        let inner = &self.inner;
        let b = self.vals.get_or_insert_with(|| new(inner));
        crate::stack::grow(|| b.write(&n.any));
    }

    fn build(&mut self) -> Any {
        let vec = match &mut self.vals {
            Some(b) => crate::stack::grow(|| b.build()),
            None => Empty::new(self.inner.clone()).into(),
        };
        Named::new(self.typ.clone(), vec).into()
    }
}

/// Go's `superBuilder` and `anyBuilder`.  The subtypes are kept as types,
/// since the vectors written may be of different contexts, and built in the
/// context of the first one.  (Defusing a super vector makes types in its
/// subtypes' context, so with a context of its own, a query would get types
/// whose IDs mean other types in the query's context.)
struct SuperBuilder {
    typ: Type,
    vals: Box<dyn Builder>,
    subtypes: Vec<Type>,
    sctx: Option<Context>,
}

impl Builder for SuperBuilder {
    fn write(&mut self, vec: &Any) {
        if vec.is_empty() {
            return;
        }
        let Any::Super(sup) = push_down(vec) else {
            panic!("vbuild: not a super vector: {}", vec.go_type());
        };
        crate::stack::grow(|| self.vals.write(&sup.values));
        self.sctx.get_or_insert_with(|| sup.subtypes.sctx().clone());
        self.subtypes.extend(sup.subtypes.types());
    }

    fn build(&mut self) -> Any {
        let values = crate::stack::grow(|| self.vals.build());
        let sctx = self.sctx.take().unwrap_or_default();
        Super::new(&sctx, self.typ.clone(), values, &self.subtypes).into()
    }
}

/// Go's `optionBuilder`.
struct OptionBuilder {
    typ: Type,
    values: Box<dyn Builder>,
    tags: Vec<u32>,
    nones: u32,
}

impl Builder for OptionBuilder {
    fn write(&mut self, vec: &Any) {
        if vec.is_empty() {
            return;
        }
        let Any::Option(option) = push_down(vec) else {
            panic!("vbuild: not an option vector: {}", vec.go_type());
        };
        option.apply(|tags, some, none| match (some, none) {
            (None, Some(none)) => {
                let n = none.len();
                self.tags
                    .resize(self.tags.len() + n as usize, OPTION_NONE_TAG);
                self.nones += n;
            }
            (Some(some), None) => {
                crate::stack::grow(|| self.values.write(some));
                self.tags
                    .resize(self.tags.len() + some.len() as usize, OPTION_SOME_TAG);
            }
            (Some(some), Some(none)) => {
                self.tags.extend_from_slice(tags);
                self.nones += none.len();
                crate::stack::grow(|| self.values.write(some));
            }
            (None, None) => {}
        });
    }

    fn build(&mut self) -> Any {
        let some = crate::stack::grow(|| self.values.build());
        if some.is_empty() {
            return OptionVec::new_none(self.typ.clone(), self.nones).into();
        }
        if self.nones == 0 {
            return OptionVec::new_some(self.typ.clone(), some).into();
        }
        OptionVec::new(
            self.typ.clone(),
            std::mem::take(&mut self.tags),
            some,
            NoneVec::new(self.nones),
        )
        .into()
    }
}

/// Go's `DynamicBuilder`: builds a [`Dynamic`] of vectors of any types,
/// with a vector for each type in the order its first values are written.
#[derive(Default)]
pub struct DynamicBuilder {
    tags: Vec<u32>,
    values: Vec<Box<dyn Builder>>,
    types: Vec<Type>,
    which: HashMap<Type, u32>,
}

impl DynamicBuilder {
    /// Go's `NewDynamicBuilder`.
    pub fn new() -> DynamicBuilder {
        DynamicBuilder::default()
    }

    /// Go's `Write`: appends the values of `vec`, which may be a
    /// [`Dynamic`] or a wrapper of one.
    pub fn write(&mut self, vec: &Any) {
        let mut vec = vec.clone();
        if crate::type_at_is_dynamic(&vec) && !matches!(vec, Any::Dynamic(_)) {
            vec = push_down(&vec);
        }
        if let Any::Dynamic(d) = &vec {
            // There's one builder per type, so vectors of the same type
            // are merged to keep their values in order.
            vec = merge_same_types_in_dynamic(d);
        }
        match &vec {
            Any::Dynamic(d) => {
                let tag_map: Vec<u32> = d.values.iter().map(|v| self.write1(v)).collect();
                self.tags
                    .extend(d.tags.iter().map(|&t| tag_map[t as usize]));
            }
            _ => {
                let tag = self.write1(&vec);
                self.tags.resize(self.tags.len() + vec.len() as usize, tag);
            }
        }
    }

    fn write1(&mut self, vec: &Any) -> u32 {
        let typ = vec.typ();
        let i = match self.which.get(&typ) {
            Some(&i) => i,
            None => {
                let i = self.values.len() as u32;
                self.values.push(new(&typ));
                self.types.push(typ.clone());
                self.which.insert(typ, i);
                i
            }
        };
        if !vec.is_empty() {
            self.values[i as usize].write(vec);
        }
        i
    }

    /// Go's `Len`: the number of values written.
    pub fn len(&self) -> u32 {
        self.tags.len() as u32
    }

    /// Returns true if no values were written.
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty()
    }

    /// Go's `BuildDynamic`: a [`Dynamic`] of the values written, after
    /// which the builder is empty.
    pub fn build_dynamic(&mut self) -> Dynamic {
        let vecs = self.values.iter_mut().map(|b| b.build()).collect();
        let tags = std::mem::take(&mut self.tags);
        *self = DynamicBuilder::new();
        Dynamic::new(tags, vecs)
    }

    /// Go's `Build`: the values written, in a [`Dynamic`] unless they're
    /// all of one type.
    pub fn build(&mut self) -> Any {
        let mut d = self.build_dynamic();
        if d.values.len() == 1 {
            return d.values.pop().expect("one vector");
        }
        d.into()
    }
}

/// Go's `MergeSameTypesInDynamic`: `d` with its vectors of the same type
/// merged into one, or the one vector if they all have the same type.
/// (Go orders the merged vectors by iterating over a map; here they're in
/// the order of the first vector of each type.)
///
/// A Dynamic of one vector is that vector, where Go returns the Dynamic
/// (a Go bug: fuse then hands it to a union builder, which panics).
pub fn merge_same_types_in_dynamic(d: &std::sync::Arc<Dynamic>) -> Any {
    if let [v] = d.values.as_slice() {
        return v.clone();
    }
    let mut order: Vec<Type> = Vec::new();
    let mut by_type: HashMap<Type, Vec<u32>> = HashMap::new();
    for (i, v) in d.values.iter().enumerate() {
        let typ = v.typ();
        by_type
            .entry(typ.clone())
            .or_insert_with(|| {
                order.push(typ);
                Vec::new()
            })
            .push(i as u32);
    }
    if order.len() == d.values.len() {
        return Any::Dynamic(d.clone());
    }
    if order.len() == 1 {
        return merge(&d.tags, &d.values);
    }
    let mut remap = vec![0u32; d.values.len()];
    let mut new_vecs = Vec::new();
    for typ in &order {
        let idx = &by_type[typ];
        if idx.len() > 1 {
            let mut tag_map = vec![-1i64; d.values.len()];
            let mut vecs = Vec::with_capacity(idx.len());
            for (i, &tag) in idx.iter().enumerate() {
                remap[tag as usize] = new_vecs.len() as u32;
                tag_map[tag as usize] = i as i64;
                vecs.push(d.values[tag as usize].clone());
            }
            let tags: Vec<u32> = d
                .tags
                .iter()
                .filter_map(|&t| u32::try_from(tag_map[t as usize]).ok())
                .collect();
            new_vecs.push(merge(&tags, &vecs));
        } else {
            remap[idx[0] as usize] = new_vecs.len() as u32;
            new_vecs.push(d.values[idx[0] as usize].clone());
        }
    }
    let tags = d.tags.iter().map(|&t| remap[t as usize]).collect();
    Dynamic::new(tags, new_vecs).into()
}

/// Go's `vbuild.Merge`: the vectors `vecs`, which have the same type, as
/// one vector with their values in the order of `tags`.
pub fn merge(tags: &[u32], vecs: &[Any]) -> Any {
    let typ = vecs[0].typ();
    let mut b = new(&typ);
    let mut starts = Vec::with_capacity(vecs.len());
    let mut k = 0u32;
    for v in vecs {
        b.write(v);
        starts.push(k);
        k += v.len();
    }
    let out = b.build();
    let mut counts = vec![0u32; vecs.len()];
    let index: Vec<u32> = tags
        .iter()
        .map(|&t| {
            let slot = starts[t as usize] + counts[t as usize];
            counts[t as usize] += 1;
            slot
        })
        .collect();
    pick(&out, &index)
}
