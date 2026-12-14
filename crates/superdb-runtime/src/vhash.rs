//! A hash table that maps tuples of key values to dense key IDs (Go's
//! `vector/vhash`), the core of aggregation and of distinct aggregates.
//!
//! Go's table hashes each key position with a specialized key type
//! (numbers, bytes, records, ...) and probes with salted open addressing.
//! This one keys a `HashMap` by the tuple's serialized form, normalized as
//! Go's key types compare values, so it finds the same groups:
//!
//! * Values are equal when their serialized forms are, except that every
//!   NaN of a float type is equal to every other at any depth.  Go's
//!   `newFloatKey` keys them all by Go's `math.NaN()` at the top level, in
//!   the fields of records (`recordKey`) and under named types
//!   (`namedKey`), but elsewhere (in arrays, unions, ...) keys values by
//!   their serialized form (`scodeKey`), so that NaNs with different bits
//!   make different groups there (a Go bug; see DIVERGENCES.md).  A table
//!   plans the normalizing of each key type once, so that it takes time
//!   linear in a value's size.
//! * Key IDs are assigned in order of first appearance.  (Go assigns them
//!   in creation order, which is first appearance except when a probe hits
//!   a salt collision, which depends on Go's random hash seed.)

use std::collections::HashMap;

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::{Context, Primitive, Type, TypeView, view};
use superdb_vector::{Any, new_value_builder, value_at};

use crate::error::{Error, Result};

/// Go's `math.Float64bits(math.NaN())`, the NaN that keys every NaN.
const NAN_BITS: u64 = 0x7FF8000000000001;

/// The key ID that [`Table::find`] reports for a key not in the table
/// (Go's `Miss`).  No key has it, since a table holds fewer keys.
pub const MISS: u32 = u32::MAX;

/// A table of distinct key tuples (Go's `vhash.Table`).
pub struct Table {
    types: Vec<Type>,
    /// How to normalize the values of each key type.
    plans: Vec<Plan>,
    /// The normalized, serialized tuple of each key, by key ID.
    ids: HashMap<Vec<u8>, u32>,
    /// The normalized body of each stored key, by key position and key ID.
    keys: Vec<Vec<Vec<u8>>>,
    /// Per-call scratch.
    b: Builder,
    tuple: Vec<u8>,
}

impl Table {
    /// Returns an empty table for keys of `types` (Go's `NewTable`).
    pub fn new(types: Vec<Type>) -> Table {
        let keys = vec![Vec::new(); types.len()];
        let plans = types.iter().map(Plan::new).collect();
        Table {
            types,
            plans,
            ids: HashMap::new(),
            keys,
            b: Builder::new(),
            tuple: Vec::new(),
        }
    }

    /// Returns the number of distinct keys in the table (Go's `Len`).
    pub fn len(&self) -> u32 {
        self.keys.first().map_or(0, |k| k.len() as u32)
    }

    /// Returns true if the table has no keys.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Looks up each row of `vecs`, one vector per key type and of that
    /// type, inserting the keys not already present.  Returns the key ID
    /// of each row and the number of keys created (Go's `FindOrInsert`).
    pub fn find_or_insert(&mut self, vecs: &[Any]) -> Result<(Vec<u32>, usize)> {
        let n = self.check(vecs)?;
        let before = self.len();
        let mut ids = Vec::with_capacity(n as usize);
        for row in 0..n {
            self.load_tuple(vecs, row);
            let id = match self.ids.get(&self.tuple) {
                Some(&id) => id,
                None => {
                    let id = self.len();
                    if id == MISS {
                        return Err(Error::new("vhash: too many keys"));
                    }
                    self.ids.insert(self.tuple.clone(), id);
                    // Split the tuple back into its bodies.
                    let mut it = scode::Iter::new(&self.tuple);
                    for k in self.keys.iter_mut() {
                        k.push(it.next_body().to_vec());
                    }
                    id
                }
            };
            ids.push(id);
        }
        Ok((ids, (self.len() - before) as usize))
    }

    /// Looks up each row of `vecs`, as for [`Table::find_or_insert`], and
    /// returns its key ID, or [`MISS`] if the key isn't in the table (Go's
    /// `Find`).
    pub fn find(&mut self, vecs: &[Any]) -> Result<Vec<u32>> {
        let n = self.check(vecs)?;
        let mut ids = Vec::with_capacity(n as usize);
        for row in 0..n {
            self.load_tuple(vecs, row);
            ids.push(self.ids.get(&self.tuple).copied().unwrap_or(MISS));
        }
        Ok(ids)
    }

    /// Checks that `vecs` fit the table's key types and returns their
    /// length.
    fn check(&self, vecs: &[Any]) -> Result<u32> {
        if vecs.len() != self.types.len() {
            return Err(Error::new(format!(
                "internal error: vhash: got {} key vectors, table expects {}",
                vecs.len(),
                self.types.len()
            )));
        }
        let n = vecs.first().map_or(0, Any::len);
        for (i, vec) in vecs.iter().enumerate() {
            if vec.len() != n {
                return Err(Error::new(
                    "internal error: vhash: key vectors have different lengths",
                ));
            }
            if matches!(vec, Any::Dynamic(_)) || vec.typ() != self.types[i] {
                return Err(Error::new(format!(
                    "internal error: vhash: key {i} doesn't have type {}",
                    self.types[i]
                )));
            }
        }
        Ok(n)
    }

    /// Sets `self.tuple` to the normalized, serialized key of `row`.
    fn load_tuple(&mut self, vecs: &[Any], row: u32) {
        self.tuple.clear();
        for (vec, plan) in vecs.iter().zip(&self.plans) {
            let (_, body) = value_at(&mut self.b, vec, row);
            append_normalized(plan, body, &mut self.tuple);
        }
    }

    /// Returns a vector of the stored keys at each key position, in key ID
    /// order (Go's `Keys`).
    pub fn keys(&self, sctx: &Context) -> Vec<Any> {
        self.types
            .iter()
            .zip(&self.keys)
            .map(|(typ, bodies)| {
                let mut b = new_value_builder(typ);
                for body in bodies {
                    b.write(body);
                }
                b.build(sctx)
            })
            .collect()
    }
}

/// How [`normalize`] treats the values of a type: its structure down to
/// its floats, made once per key type so that normalizing a value takes
/// time linear in its size.
enum Plan {
    /// No floats: the body as it is.
    Copy,
    Float(Primitive),
    Record(Vec<Plan>),
    Array(Box<Plan>),
    Set(Box<Plan>),
    Map(Box<Plan>, Box<Plan>),
    Union(Vec<Plan>),
    Option(Box<Plan>),
}

/// Drops a plan without recursion, as plans can be as deep as types.
impl Drop for Plan {
    fn drop(&mut self) {
        let mut work: Vec<Plan> = Vec::new();
        let take = |plan: &mut Plan, work: &mut Vec<Plan>| match plan {
            Plan::Record(ps) | Plan::Union(ps) => work.append(ps),
            Plan::Array(p) | Plan::Set(p) | Plan::Option(p) => {
                work.push(std::mem::replace(&mut **p, Plan::Copy))
            }
            Plan::Map(k, v) => {
                work.push(std::mem::replace(&mut **k, Plan::Copy));
                work.push(std::mem::replace(&mut **v, Plan::Copy));
            }
            Plan::Copy | Plan::Float(_) => {}
        };
        take(self, &mut work);
        while let Some(mut plan) = work.pop() {
            // Its children move to the worklist, so dropping it doesn't
            // recurse.
            take(&mut plan, &mut work);
        }
    }
}

impl Plan {
    fn new(typ: &Type) -> Plan {
        superdb_vector::stack::grow(|| {
            let plan = match view(typ) {
                TypeView::Named(_, t) | TypeView::Error(t) => return Plan::new(t),
                TypeView::Primitive(
                    p @ (Primitive::Float16 | Primitive::Float32 | Primitive::Float64),
                ) => Plan::Float(p),
                TypeView::Record(fields) => {
                    Plan::Record(fields.iter().map(|f| Plan::new(&f.ty)).collect())
                }
                TypeView::Array(t) => Plan::Array(Box::new(Plan::new(t))),
                TypeView::Set(t) => Plan::Set(Box::new(Plan::new(t))),
                TypeView::Map(k, v) => Plan::Map(Box::new(Plan::new(k)), Box::new(Plan::new(v))),
                TypeView::Union(types) => Plan::Union(types.iter().map(Plan::new).collect()),
                TypeView::Option(t) => Plan::Option(Box::new(Plan::new(t))),
                _ => Plan::Copy,
            };
            if plan.is_copy() { Plan::Copy } else { plan }
        })
    }

    /// Reports whether the plan has no floats, given that its parts are
    /// [`Plan::Copy`] if they have none.
    fn is_copy(&self) -> bool {
        let copy = |p: &Plan| matches!(p, Plan::Copy);
        match self {
            Plan::Copy => true,
            Plan::Float(_) => false,
            Plan::Record(ps) | Plan::Union(ps) => ps.iter().all(copy),
            Plan::Array(p) | Plan::Set(p) | Plan::Option(p) => copy(p),
            Plan::Map(k, v) => copy(k) && copy(v),
        }
    }
}

/// Appends to `out` the body `body` of a value whose type has `plan`,
/// with each float at any depth normalized: a NaN becomes Go's NaN.  The
/// bodies of sets and maps are then normalized again, as NaNs that were
/// different may now sort or compare differently.  (Values under super
/// types are keyed by their encodings.)
fn normalize(plan: &Plan, body: &[u8], out: &mut Vec<u8>) {
    superdb_vector::stack::grow(|| match plan {
        Plan::Copy => out.extend_from_slice(body),
        Plan::Float(p) if !body.is_empty() && scode::decode_float(body).is_nan() => {
            let nan = f64::from_bits(NAN_BITS);
            let enc = match p {
                Primitive::Float16 => scode::encode_float16(nan as f32),
                Primitive::Float32 => scode::encode_float32(nan as f32),
                _ => scode::encode_float64(nan),
            };
            out.extend_from_slice(&enc);
        }
        Plan::Float(_) => out.extend_from_slice(body),
        Plan::Record(fields) => {
            let mut it = scode::Iter::new(body);
            for f in fields {
                if it.done() {
                    break;
                }
                append_normalized(f, it.next_body(), out);
            }
        }
        Plan::Array(elem) => {
            let mut it = scode::Iter::new(body);
            while !it.done() {
                append_normalized(elem, it.next_body(), out);
            }
        }
        Plan::Set(elem) => {
            let start = out.len();
            let mut it = scode::Iter::new(body);
            while !it.done() {
                append_normalized(elem, it.next_body(), out);
            }
            let set = scode::normalize_set(&out[start..]);
            out.truncate(start);
            out.extend_from_slice(&set);
        }
        Plan::Map(key, val) => {
            let start = out.len();
            let mut it = scode::Iter::new(body);
            while !it.done() {
                append_normalized(key, it.next_body(), out);
                if it.done() {
                    break;
                }
                append_normalized(val, it.next_body(), out);
            }
            let map = scode::normalize_map(&out[start..]);
            out.truncate(start);
            out.extend_from_slice(&map);
        }
        Plan::Union(types) => {
            let mut it = scode::Iter::new(body);
            let tag_body = it.next_body();
            let tag = scode::decode_uint(tag_body) as usize;
            match types.get(tag) {
                Some(t) if !it.done() => {
                    scode::append(out, tag_body);
                    append_normalized(t, it.next_body(), out);
                }
                _ => out.extend_from_slice(body),
            }
        }
        Plan::Option(inner) => {
            let mut it = scode::Iter::new(body);
            let tag_body = it.next_body();
            if it.done() {
                out.extend_from_slice(body);
            } else {
                scode::append(out, tag_body);
                append_normalized(inner, it.next_body(), out);
            }
        }
    })
}

/// Appends the normalized `body` to `out` as an element (its length, then
/// its bytes).  It's normalized in place: normalizing keeps a body's
/// length unless a set or map loses duplicates, which moves it.
fn append_normalized(plan: &Plan, body: &[u8], out: &mut Vec<u8>) {
    if let Plan::Copy = plan {
        scode::append(out, body);
        return;
    }
    let start = out.len();
    put_uvarint(out, body.len() as u64);
    let content = out.len();
    normalize(plan, body, out);
    if out.len() - content != body.len() {
        let normalized = out.split_off(content);
        out.truncate(start);
        scode::append(out, &normalized);
    }
}

/// Appends the uvarint encoding of `v` to `buf`, as scode encodes
/// lengths.
fn put_uvarint(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push(v as u8 | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A NaN other than Go's.
    const OTHER_NAN: u64 = 0x7FF8000000000002;

    fn nan(bits: u64) -> Vec<u8> {
        scode::encode_float64(f64::from_bits(bits)).to_vec()
    }

    /// A vector of type `typ` of values with `bodies`.
    fn vec_of(sctx: &Context, typ: &Type, bodies: &[Vec<u8>]) -> Any {
        let mut b = new_value_builder(typ);
        for body in bodies {
            b.write(body);
        }
        b.build(sctx)
    }

    fn container(elems: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for e in elems {
            scode::append(&mut out, e);
        }
        out
    }

    fn ids(sctx: &Context, typ: &Type, bodies: &[Vec<u8>]) -> Vec<u32> {
        let mut t = Table::new(vec![typ.clone()]);
        let (ids, _) = t.find_or_insert(&[vec_of(sctx, typ, bodies)]).unwrap();
        ids
    }

    #[test]
    fn nans_in_containers() {
        let sctx = Context::new();
        let (a, b) = (nan(NAN_BITS), nan(OTHER_NAN));
        let one = scode::encode_float64(1.0).to_vec();

        let arr = sctx.lookup_type_array(&Type::FLOAT64);
        let bodies = [
            container(&[&a]),
            container(&[&b]),
            container(&[&one, &b]),
            container(&[&one, &a]),
        ];
        assert_eq!(ids(&sctx, &arr, &bodies), [0, 0, 1, 1]);

        // Arrays of records of NaNs.
        let rec = sctx
            .lookup_type_record(vec![superdb::Field::new("x", Type::FLOAT64)])
            .unwrap();
        let arr_rec = sctx.lookup_type_array(&rec);
        let bodies = [
            container(&[&container(&[&a])]),
            container(&[&container(&[&b])]),
        ];
        assert_eq!(ids(&sctx, &arr_rec, &bodies), [0, 0]);

        // Unions.
        let union = sctx
            .lookup_type_union(&[Type::FLOAT64, Type::STRING])
            .unwrap();
        let tag = scode::encode_uint(0).to_vec();
        let bodies = [container(&[&tag, &a]), container(&[&tag, &b])];
        assert_eq!(ids(&sctx, &union, &bodies), [0, 0]);

        // Sets, where the NaNs become one element.
        let set = sctx.lookup_type_set(&Type::FLOAT64);
        let bodies = [
            scode::normalize_set(&container(&[&a, &b])),
            container(&[&a]),
        ];
        assert_eq!(ids(&sctx, &set, &bodies), [0, 0]);

        // Different NaNs nested deeply.
        let mut typ = Type::FLOAT64;
        let (mut x, mut y) = (a.clone(), b.clone());
        for _ in 0..2_000 {
            typ = sctx.lookup_type_array(&typ);
            x = container(&[&x]);
            y = container(&[&y]);
        }
        assert_eq!(ids(&sctx, &typ, &[x, y]), [0, 0]);
    }

    /// Normalizing takes time linear in a value's size, however deep: 200
    /// rows of 1000 nested arrays of a float.
    #[test]
    fn deep_floats() {
        let sctx = Context::new();
        let mut typ = Type::FLOAT64;
        let mut body = scode::encode_float64(1.0).to_vec();
        for _ in 0..1000 {
            typ = sctx.lookup_type_array(&typ);
            body = container(&[&body]);
        }
        let bodies = vec![body; 200];
        let start = std::time::Instant::now();
        assert_eq!(ids(&sctx, &typ, &bodies), vec![0; 200]);
        eprintln!("deep_floats: {:?}", start.elapsed());
    }

    /// Deep plans drop without overflowing the stack.
    #[test]
    fn deep_plans_drop() {
        let sctx = Context::new();
        let float = || Type::FLOAT64;
        type Chain<'a> = Box<dyn Fn(&Type) -> Type + 'a>;
        let mut chains: Vec<Chain> = vec![
            Box::new(|t: &Type| {
                sctx.lookup_type_record(vec![superdb::Field::new("a", t.clone())])
                    .unwrap()
            }),
            Box::new(|t: &Type| sctx.lookup_type_array(t)),
            Box::new(|t: &Type| sctx.lookup_type_set(t)),
            Box::new(|t: &Type| {
                let a = sctx.lookup_type_array(t);
                sctx.lookup_type_union(&[a, Type::STRING]).unwrap()
            }),
        ];
        for chain in chains.drain(..) {
            let mut typ = float();
            for _ in 0..10_000 {
                typ = chain(&typ);
            }
            let plan = Plan::new(&typ);
            assert!(!plan.is_copy());
            drop(plan);
        }
    }
}
