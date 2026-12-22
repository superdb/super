//! The key of the types without keys of their own (Go's
//! `vector/vhash/scode.go`): arrays, sets, maps, unions, enums, options
//! and super types.

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::{Context, Primitive, Type, TypeView, view};
use superdb_vector::{Any, BytesTable, new_value_builder};

use super::fixed::NAN_BITS;
use super::hash::hash_bytes;
use super::key::{Key, hash_rows, resolve, rows_of};

/// A key whose values are stored as their bodies, compared byte-wise (Go's
/// `scodeKey`).  Every NaN of a float type in a body is made Go's NaN, as
/// the float keys key them, so NaNs with different bits are one value at
/// any depth.  (Go's `scodeKey` keys bodies as they are, so that such NaNs
/// in arrays, unions, ... make different keys; see DIVERGENCES.md.)
///
/// Unlike Go's, it resolves view, dict and const vectors as the other keys
/// do, so when the base has fewer values than there are rows (e.g., a
/// const error), each base value is serialized and hashed once.
pub(super) struct ScodeKey {
    typ: Type,
    plan: Plan,
    vals: BytesTable,

    // The bound input: normalized bodies by slot of the base if indexed,
    // and otherwise by row.
    input: BytesTable,
    index: Vec<u32>,
    indexed: bool,
    base_h: Vec<u64>,
    b: Builder,
    body: Vec<u8>,
}

impl ScodeKey {
    pub(super) fn new(typ: &Type) -> ScodeKey {
        ScodeKey {
            typ: typ.clone(),
            plan: Plan::new(typ),
            vals: BytesTable::new_empty(0),
            input: BytesTable::new_empty(0),
            index: Vec::new(),
            indexed: false,
            base_h: Vec::new(),
            b: Builder::new(),
            body: Vec::new(),
        }
    }

    /// Appends the normalized body of the value at `slot` of `vec` to the
    /// input.
    fn load(&mut self, vec: &Any, slot: u32) {
        self.b.truncate();
        vec.serialize(&mut self.b, slot);
        let body = scode::body(self.b.bytes());
        if let Plan::Copy = self.plan {
            self.input.append(body);
        } else {
            self.body.clear();
            normalize(&self.plan, body, &mut self.body);
            self.input.append(&self.body);
        }
    }

    /// The slot in the input of row `row`.
    #[inline(always)]
    fn slot(&self, row: u32) -> u32 {
        if self.indexed {
            self.index[row as usize]
        } else {
            row
        }
    }
}

impl Key for ScodeKey {
    fn bind(&mut self, vec: &Any, outer: Option<&[u32]>) {
        self.input.reset();
        let mut index = std::mem::take(&mut self.index);
        let (base, indexed) = resolve(vec, outer, &mut index);
        let n = base.len();
        if indexed && (n as usize) < index.len() {
            // Fewer base values than rows: serialize each base value once.
            for slot in 0..n {
                self.load(base, slot);
            }
            self.indexed = true;
        } else if indexed {
            for &slot in &index {
                self.load(base, slot);
            }
            self.indexed = false;
        } else {
            for slot in 0..rows_of(vec, outer) as u32 {
                self.load(base, slot);
            }
            self.indexed = false;
        }
        self.index = index;
    }

    fn hash(&mut self, hashes: &mut [u64], first: bool) {
        let input = &self.input;
        hash_rows(
            hashes,
            first,
            input.len() as usize,
            self.indexed.then_some(&self.index[..]),
            &mut self.base_h,
            |slot| hash_bytes(input.bytes(slot as u32)),
        );
    }

    fn equal(&self, rows: &[u32], key_ids: &[u32], eq: &mut [bool]) {
        for ((eq, &row), &id) in eq.iter_mut().zip(rows).zip(key_ids) {
            *eq &= self.input.bytes(self.slot(row)) == self.vals.bytes(id);
        }
    }

    fn append(&mut self, rows: &[u32]) {
        for &row in rows {
            self.vals.append(self.input.bytes(self.slot(row)));
        }
    }

    fn unbind(&mut self) {
        self.input.reset();
    }

    fn vector(&self, sctx: &Context) -> Any {
        let mut b = new_value_builder(&self.typ);
        for id in 0..self.vals.len() {
            b.write(self.vals.bytes(id));
        }
        b.build(sctx)
    }
}

/// How [`normalize`] treats the values of a type: its structure down to
/// its floats, made once per key type so that normalizing a value takes
/// time linear in its size.
pub(super) enum Plan {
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
    pub(super) fn new(typ: &Type) -> Plan {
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
    pub(super) fn is_copy(&self) -> bool {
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
pub(super) fn normalize(plan: &Plan, body: &[u8], out: &mut Vec<u8>) {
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
pub(super) fn append_normalized(plan: &Plan, body: &[u8], out: &mut Vec<u8>) {
    if let Plan::Copy = plan {
        scode::append(out, body);
        return;
    }
    let start = out.len();
    scode::put_uvarint(out, body.len() as u64);
    let content = out.len();
    normalize(plan, body, out);
    if out.len() - content != body.len() {
        let normalized = out.split_off(content);
        out.truncate(start);
        scode::append(out, &normalized);
    }
}
