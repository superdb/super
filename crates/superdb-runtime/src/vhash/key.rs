//! The keys of a table, one per key position (Go's `vector/vhash/key.go`,
//! `record.go`, `named.go` and `none.go`).

use superdb_vector::stack::grow;
use superdb_vector::types::{Context, Primitive, Type, TypeView, view};
use superdb_vector::{Any, Error, Missing, Named, NoneVec, Null, Record};

use super::bytes::BytesKey;
use super::fixed::{FixedKey, TypeKey};
use super::hash::combine;
use super::scode::ScodeKey;

/// The stored keys of one key position, in key ID order, and the input
/// batch bound to it (Go's `key`).
pub(super) trait Key: Send + Sync {
    /// Attaches `vec` as the current input batch.  If `outer` is given,
    /// input row `i` is the value at slot `outer[i]` of `vec` (e.g., the
    /// slots of a record's field under a view of the record).
    fn bind(&mut self, vec: &Any, outer: Option<&[u32]>);
    /// Writes the hash of each input row into `hashes`, or if `first` is
    /// false, folds it into `hashes`, which holds the hashes of the
    /// preceding key positions (Go's `hash` and `combineHash`).
    fn hash(&mut self, hashes: &mut [u64], first: bool);
    /// Clears `eq[i]` when input row `rows[i]` differs from stored key
    /// `key_ids[i]`.
    fn equal(&self, rows: &[u32], key_ids: &[u32], eq: &mut [bool]);
    /// Stores input rows `rows` as new keys.
    fn append(&mut self, rows: &[u32]);
    /// Drops the input batch.
    fn unbind(&mut self);
    /// Returns a vector of the stored keys.
    fn vector(&self, sctx: &Context) -> Any;
}

pub(super) type BoxKey = Box<dyn Key>;

/// Returns the key for values of type `typ` (Go's `newKey`).
pub(super) fn new_key(typ: &Type) -> BoxKey {
    grow(|| match view(typ) {
        TypeView::Named(_, inner) | TypeView::Error(inner) => Box::new(WrapKey {
            typ: typ.clone(),
            key: new_key(inner),
        }),
        TypeView::Primitive(p) => {
            use Primitive as P;
            let key: BoxKey = match p {
                P::Int8 | P::Int16 | P::Int32 | P::Int64 | P::Duration | P::Timestamp => {
                    Box::new(FixedKey::int(typ))
                }
                P::Uint8 | P::Uint16 | P::Uint32 | P::Uint64 => Box::new(FixedKey::uint(typ)),
                P::Float16 | P::Float32 | P::Float64 => Box::new(FixedKey::float(typ, p)),
                P::Bool => Box::new(FixedKey::bool()),
                P::Uuid => Box::new(FixedKey::uuid()),
                P::Ip => Box::new(FixedKey::ip()),
                P::Net => Box::new(FixedKey::net()),
                P::String | P::Bytes => Box::new(BytesKey::new(p == P::String)),
                P::Type => Box::new(TypeKey::new()),
                P::Null | P::None | P::Missing => Box::new(UnitKey { kind: p, n: 0 }),
                _ => Box::new(ScodeKey::new(typ)),
            };
            key
        }
        TypeView::Record(_) => Box::new(RecordKey::new(typ)),
        // Everything else (arrays, sets, maps, unions, enums, options,
        // super types and ref types) is keyed by its serialized form.
        _ => Box::new(ScodeKey::new(typ)),
    })
}

/// Resolves `vec`, whose input rows are its slots or, if `outer` is
/// given, the slots in `outer`, to its base vector and, in `index`, the
/// slot in the base of each input row (Go's `resolveVec`).  Returns the
/// base and whether the rows are indexed; if not, row `i` is slot `i` of
/// the base.  Unlike Go's, it sees through any nesting of named, error,
/// view, dict and const vectors.
pub(super) fn resolve<'a>(
    vec: &'a Any,
    outer: Option<&[u32]>,
    index: &mut Vec<u32>,
) -> (&'a Any, bool) {
    let mut indexed = false;
    if let Some(outer) = outer {
        index.clear();
        index.extend_from_slice(outer);
        indexed = true;
    }
    let mut v = vec;
    loop {
        v = match v {
            Any::Named(n) => &n.any,
            // An error's body is its value's.
            Any::Error(e) => &e.vals,
            Any::NoRip(n) => &n.any,
            Any::Control(c) => &c.any,
            Any::Labeled(l) => l.any.as_ref().expect("end of stream"),
            Any::View(w) => {
                if indexed {
                    for slot in index.iter_mut() {
                        *slot = w.index[*slot as usize];
                    }
                } else {
                    index.clear();
                    index.extend_from_slice(&w.index);
                    indexed = true;
                }
                &w.any
            }
            Any::Dict(d) => {
                if indexed {
                    for slot in index.iter_mut() {
                        *slot = u32::from(d.index[*slot as usize]);
                    }
                } else {
                    index.clear();
                    index.extend(d.index.iter().map(|&s| u32::from(s)));
                    indexed = true;
                }
                &d.any
            }
            Any::Const(c) => {
                if indexed {
                    index.fill(0);
                } else {
                    index.clear();
                    index.resize(v.len() as usize, 0);
                    indexed = true;
                }
                &c.any
            }
            _ => return (v, indexed),
        }
    }
}

/// Panics for a key vector that isn't of the variant its type implies.
pub(super) fn bad_vector(vec: &Any) -> ! {
    panic!("vhash: unexpected {} vector for a key", vec.go_type())
}

/// The number of rows of an input batch.
pub(super) fn rows_of(vec: &Any, outer: Option<&[u32]>) -> usize {
    outer.map_or(vec.len() as usize, <[u32]>::len)
}

/// Sets or folds the hash `f(i)` of each row `i` into `hashes`.
#[inline(always)]
pub(super) fn fill(hashes: &mut [u64], first: bool, f: impl Fn(usize) -> u64) {
    if first {
        for (i, h) in hashes.iter_mut().enumerate() {
            *h = f(i);
        }
    } else {
        for (i, h) in hashes.iter_mut().enumerate() {
            *h = combine(*h, f(i));
        }
    }
}

/// Hashes the rows of a base of `n` values with `hash(slot)`, through
/// `index` if the rows are indexed.  When the base has fewer values than
/// there are rows (e.g., a dict or const), each base value is hashed once,
/// into `base_h` (Go's `hashBase`).
#[inline(always)]
pub(super) fn hash_rows(
    hashes: &mut [u64],
    first: bool,
    n: usize,
    index: Option<&[u32]>,
    base_h: &mut Vec<u64>,
    hash: impl Fn(usize) -> u64,
) {
    match index {
        None => fill(hashes, first, hash),
        Some(index) if n < index.len() => {
            base_h.clear();
            base_h.extend((0..n).map(&hash));
            let base_h = &base_h[..];
            fill(hashes, first, |i| base_h[index[i] as usize]);
        }
        Some(index) => fill(hashes, first, |i| hash(index[i] as usize)),
    }
}

/// The hash of every value of a type with only one value (none, null,
/// missing and the empty record).  Any nonzero constant works since a key
/// position holds values of one type.
const UNIT_HASH: u64 = 0x9e3779b97f4a7c15;

/// A key of type none, null or missing (Go's `noneKey` and `nullKey`).
/// Every value is equal, so only the number of stored keys is kept.
struct UnitKey {
    kind: Primitive,
    n: u32,
}

impl Key for UnitKey {
    fn bind(&mut self, _: &Any, _: Option<&[u32]>) {}

    fn hash(&mut self, hashes: &mut [u64], first: bool) {
        fill(hashes, first, |_| UNIT_HASH);
    }

    fn equal(&self, _: &[u32], _: &[u32], _: &mut [bool]) {}

    fn append(&mut self, rows: &[u32]) {
        self.n += rows.len() as u32;
    }

    fn unbind(&mut self) {}

    fn vector(&self, _: &Context) -> Any {
        match self.kind {
            Primitive::Null => Null::new(self.n).into(),
            Primitive::Missing => Missing::new(self.n).into(),
            _ => NoneVec::new(self.n).into(),
        }
    }
}

/// A key of a record type (Go's `recordKey`).  Each field is stored by a
/// key of its own, and the rows of the fields line up with the rows of
/// the record.
struct RecordKey {
    typ: Type,
    fields: Vec<BoxKey>,
    n: u32,
    /// Scratch: the slots of the input rows in the record's base.
    index: Vec<u32>,
}

impl RecordKey {
    fn new(typ: &Type) -> RecordKey {
        let TypeView::Record(fields) = view(typ) else {
            unreachable!()
        };
        RecordKey {
            typ: typ.clone(),
            fields: fields.iter().map(|f| new_key(&f.ty)).collect(),
            n: 0,
            index: Vec::new(),
        }
    }
}

impl Key for RecordKey {
    fn bind(&mut self, vec: &Any, outer: Option<&[u32]>) {
        if self.fields.is_empty() {
            return;
        }
        let (base, indexed) = resolve(vec, outer, &mut self.index);
        let Any::Record(rec) = base else {
            bad_vector(base)
        };
        let index = indexed.then_some(&self.index[..]);
        grow(|| {
            for (f, vec) in self.fields.iter_mut().zip(&rec.fields) {
                f.bind(vec, index);
            }
        })
    }

    fn hash(&mut self, hashes: &mut [u64], first: bool) {
        if self.fields.is_empty() {
            fill(hashes, first, |_| UNIT_HASH);
            return;
        }
        // The fields' hashes fold into the running hash as if each were a
        // key position of its own.
        grow(|| {
            let mut first = first;
            for f in &mut self.fields {
                f.hash(hashes, first);
                first = false;
            }
        })
    }

    fn equal(&self, rows: &[u32], key_ids: &[u32], eq: &mut [bool]) {
        grow(|| {
            for f in &self.fields {
                f.equal(rows, key_ids, eq);
            }
        })
    }

    fn append(&mut self, rows: &[u32]) {
        grow(|| {
            for f in &mut self.fields {
                f.append(rows);
            }
        });
        self.n += rows.len() as u32;
    }

    fn unbind(&mut self) {
        grow(|| {
            for f in &mut self.fields {
                f.unbind();
            }
        })
    }

    fn vector(&self, sctx: &Context) -> Any {
        let fields = grow(|| self.fields.iter().map(|f| f.vector(sctx)).collect());
        Record::new(self.typ.clone(), fields, self.n).into()
    }
}

/// Drops a record's field keys on a stack grown as needed, as keys nest as
/// deeply as their types.
impl Drop for RecordKey {
    fn drop(&mut self) {
        let fields = std::mem::take(&mut self.fields);
        grow(|| drop(fields));
    }
}

/// A key of a named type (Go's `namedKey`) or of an error type: the key
/// of its underlying type, whose vector it wraps.  [`resolve`] sees
/// through named and error vectors.  (Go keys errors by their serialized
/// form, but an error's body is its value's, so its value's key finds the
/// same groups, a column at a time.)
struct WrapKey {
    typ: Type,
    key: BoxKey,
}

impl Key for WrapKey {
    fn bind(&mut self, vec: &Any, outer: Option<&[u32]>) {
        grow(|| self.key.bind(vec, outer))
    }

    fn hash(&mut self, hashes: &mut [u64], first: bool) {
        grow(|| self.key.hash(hashes, first))
    }

    fn equal(&self, rows: &[u32], key_ids: &[u32], eq: &mut [bool]) {
        grow(|| self.key.equal(rows, key_ids, eq))
    }

    fn append(&mut self, rows: &[u32]) {
        grow(|| self.key.append(rows))
    }

    fn unbind(&mut self) {
        grow(|| self.key.unbind())
    }

    fn vector(&self, sctx: &Context) -> Any {
        let vec = grow(|| self.key.vector(sctx));
        match view(&self.typ) {
            TypeView::Error(_) => Error::new(self.typ.clone(), vec).into(),
            _ => Named::new(self.typ.clone(), vec).into(),
        }
    }
}

impl Drop for WrapKey {
    fn drop(&mut self) {
        let key = std::mem::replace(
            &mut self.key,
            Box::new(UnitKey {
                kind: Primitive::None,
                n: 0,
            }),
        );
        grow(|| drop(key));
    }
}
