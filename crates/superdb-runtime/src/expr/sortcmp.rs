//! Comparing the rows of vectors by sort keys (Go's
//! `runtime/expr/sortcmp.go`).

use std::cmp::Ordering;
use std::sync::Arc;

use superdb_dag::{Nulls, Which};
use superdb_vector::scode::Builder;
use superdb_vector::types::{Primitive, Type};
use superdb_vector::{
    APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, ApplyOpt, bool_value, float_value, int_value,
    uint_value, under, value_at,
};

use crate::context::Context;
use crate::expr::coerce::{compare_floats, is_float, is_signed, is_unsigned};
use crate::expr::function::math::compare::compare_values;
use crate::expr::{BoxEval, Evaluator, SuperDefuse, apply_all};

/// A sort key: an expression and the order and position of nulls by which
/// its values are sorted (Go's `SortExpr`).
pub struct SortExpr {
    pub eval: BoxEval,
    pub order: Which,
    pub nulls: Nulls,
}

impl SortExpr {
    /// Go's `NewSortExpr`.
    pub fn new(eval: BoxEval, order: Which, nulls: Nulls) -> SortExpr {
        SortExpr { eval, order, nulls }
    }

    /// Go's `nullsMax`: true if null sorts as the maximum value.
    fn nulls_max(&self) -> bool {
        matches!(
            (self.order, self.nulls),
            (Which::Asc, Nulls::Last) | (Which::Desc, Nulls::First)
        )
    }
}

/// Compares the rows of vectors by a list of sort keys (Go's
/// `Comparator`).  It orders values as Go's `samexpr.Comparator` does but
/// evaluates the sort keys a vector at a time and compares the common
/// types natively, so it reads only the sort keys of each row.
///
/// Sort keys are defused (as the `defuse` function defuses values) as
/// they're evaluated, so a key compares by the values under its super
/// values at every level: `1::any` sorts as `1`, and `[1::any]` as `[1]`.
/// Sort, top and merge all compare through here, whether their keys are
/// given or guessed.  (Go compares the bodies of super values byte by
/// byte in sort and unwraps only a top-level super value in top; see
/// port/DIVERGENCES.md.)
pub struct Comparator {
    exprs: Vec<SortExpr>,
    /// Defuses the super values in sort keys.  A key with no super type
    /// in its type is passed through unchanged.
    defuse: SuperDefuse,
}

/// The sort keys of the rows of a vector (Go's `SortKeys`).
pub struct SortKeys {
    cols: Vec<SortCol>,
}

impl SortKeys {
    /// The bytes of memory taken by the copies of the keys that the sort
    /// keys hold (not by the vectors of keys they refer to).
    pub fn mem_size(&self) -> usize {
        self.cols.iter().map(SortCol::mem_size).sum()
    }

    /// Reports whether the rows of all of `keys`, which a comparator
    /// evaluated, are in a total order by its comparisons, so that every
    /// stable sort orders them the same way.  Numbers of different types
    /// compare as floats when one is a float, which isn't transitive
    /// (2^53+1 equals 2^53 as a float, which equals 2^53), and arrays,
    /// sets and 128-bit integers may hold or be such numbers.
    pub fn total_order<'a>(keys: impl IntoIterator<Item = &'a SortKeys>) -> bool {
        let mut masks: Vec<u32> = Vec::new();
        for k in keys {
            masks.resize(k.cols.len(), 0);
            for (m, col) in masks.iter_mut().zip(&k.cols) {
                for p in &col.parts {
                    // Values compared bytewise are in a total order.
                    if p.class != Class::Other || !p.bytewise {
                        *m |= 1 << p.class as u32;
                    }
                }
            }
        }
        let bit = |c: Class| 1u32 << c as u32;
        masks.iter().all(|&m| {
            m & bit(Class::Other) == 0
                && !(m & bit(Class::Float) != 0 && m & (bit(Class::Int) | bit(Class::Uint)) != 0)
        })
    }
}

impl Comparator {
    /// Go's `NewComparator`.  `rctx` gives the type context in which
    /// sort keys are defused.
    pub fn new(rctx: &Arc<Context>, exprs: Vec<SortExpr>) -> Comparator {
        Comparator {
            exprs,
            defuse: SuperDefuse::new(rctx),
        }
    }

    /// Evaluates the sort keys of the rows of `vec` (Go's `Eval`),
    /// defusing them (see [`Comparator`]).
    pub fn eval(&mut self, vec: &Any) -> SortKeys {
        let defuse = &mut self.defuse;
        let cols = self
            .exprs
            .iter_mut()
            .map(|e| {
                let vec = defuse.eval(&e.eval.eval(vec));
                SortCol::new(&defuse.sctx, &vec, APPLY_RIP_UNIONS | APPLY_RIP_SUPERS)
            })
            .collect();
        SortKeys { cols }
    }

    /// [`Comparator::eval`] without defusing the sort keys, as if they were
    /// of named types, which defusing leaves as they are.
    pub fn eval_fused(&mut self, vec: &Any) -> SortKeys {
        let sctx = &self.defuse.sctx;
        let exprs = self.exprs.iter_mut();
        SortKeys {
            cols: exprs
                .map(|e| SortCol::new(sctx, &e.eval.eval(vec), APPLY_RIP_UNIONS))
                .collect(),
        }
    }

    /// Compares row `i` of `a` with row `j` of `b` (Go's `Compare`).
    pub fn compare(&self, a: &SortKeys, i: u32, b: &SortKeys, j: u32) -> Ordering {
        self.compare_from(0, a, i, b, j)
    }

    /// [`Comparator::compare`] by the sort keys from the `first`th on.
    fn compare_from(&self, first: usize, a: &SortKeys, i: u32, b: &SortKeys, j: u32) -> Ordering {
        for (k, e) in self.exprs.iter().enumerate().skip(first) {
            let (mut pa, mut ia) = a.cols[k].lookup(i);
            let (mut pb, mut ib) = b.cols[k].lookup(j);
            if e.order == Which::Desc {
                (pa, ia, pb, ib) = (pb, ib, pa, ia);
            }
            let v = self.compare_parts(pa, ia, pb, ib, e.nulls_max());
            if v != Ordering::Equal {
                return v;
            }
        }
        Ordering::Equal
    }

    /// Go's `compareParts`: compares the value at slot `i` of `a` with the
    /// value at slot `j` of `b` as `samexpr.Comparator` compares values.
    fn compare_parts(
        &self,
        a: &SortPart,
        i: u32,
        b: &SortPart,
        j: u32,
        nulls_max: bool,
    ) -> Ordering {
        let (null_a, null_b) = (a.class == Class::Null, b.class == Class::Null);
        match (null_a, null_b) {
            (true, true) => return Ordering::Equal,
            (true, false) if nulls_max => return Ordering::Greater,
            (true, false) => return Ordering::Less,
            (false, true) if nulls_max => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            (false, false) => {}
        }
        if a.is_number() && b.is_number() {
            return compare_numbers(a, i, b, j);
        }
        let (aid, bid) = (a.typ.id(), b.typ.id());
        let numbers = crate::expr::coerce::is_number(aid) && crate::expr::coerce::is_number(bid);
        // Compare the types, not their IDs, which mean different types in
        // different contexts.
        if a.typ != b.typ && !numbers {
            return superdb::compare_types(&a.typ, &b.typ);
        }
        match (a.class, b.class) {
            (Class::Bool, _) => a.bools[i as usize].cmp(&b.bools[j as usize]),
            // Go compares bytes with bytes.Compare and strings with
            // cmp.Compare, both bytewise, and other values of the same
            // type whose order is their bodies' bytewise.
            (Class::Body, _) => a.body(i).cmp(b.body(j)),
            (Class::Other, Class::Other) if a.bytewise && b.bytewise => a.body(i).cmp(b.body(j)),
            // Other types, and 128-bit integers compared with other
            // numbers, compare as values, from the bodies kept.
            _ => compare_values((&a.typ, a.body(i)), (&b.typ, b.body(j)), nulls_max).cmp(&0),
        }
    }
}

/// Order-preserving prefixes of the first sort key of rows, so a sort can
/// compare most pairs of rows by a number held with the row (see
/// [`Comparator::prefixer`]).
pub struct Prefixer {
    desc: bool,
    nulls_max: bool,
    /// The class of the non-null values.
    class: Class,
}

/// A row's place in the order of the first sort key: nulls before or
/// after all values, and, for a value, a prefix of its key.  Rows whose
/// prefixes differ compare as their prefixes do.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Prefix {
    /// 0 for a null sorted first, 1 for a value, 2 for a null sorted last.
    rank: u8,
    /// The key's order-preserving bits (the first eight bytes of a body).
    bits: u64,
}

impl Comparator {
    /// A [`Prefixer`] for rows whose sort keys are `keys`, if their first
    /// sort keys are nulls and values of one class whose prefixes order
    /// them as [`Comparator::compare`] does: numbers of one class, bools,
    /// or values compared bytewise of one type.  The keys must be in a
    /// total order (see [`SortKeys::total_order`]).
    pub fn prefixer<'a>(&self, keys: impl IntoIterator<Item = &'a SortKeys>) -> Option<Prefixer> {
        let e = self.exprs.first()?;
        let mut class = None;
        let mut typ: Option<&Type> = None;
        for k in keys {
            for p in &k.cols[0].parts {
                let c = match p.class {
                    Class::Null => continue,
                    Class::Body => Class::Body,
                    Class::Other if p.bytewise => Class::Body,
                    Class::Other => return None,
                    c => c,
                };
                if *class.get_or_insert(c) != c {
                    return None;
                }
                // Bodies of different types compare by their types.
                if c == Class::Body && **typ.get_or_insert(&p.typ) != p.typ {
                    return None;
                }
            }
        }
        Some(Prefixer {
            desc: e.order == Which::Desc,
            nulls_max: e.nulls_max(),
            class: class.unwrap_or(Class::Null),
        })
    }

    /// Compares rows `i` of `a` and `j` of `b`, whose prefixes by
    /// `prefixer` are equal.
    pub fn compare_prefixed(
        &self,
        prefixer: &Prefixer,
        a: &SortKeys,
        i: u32,
        b: &SortKeys,
        j: u32,
    ) -> Ordering {
        if prefixer.class == Class::Body {
            let (pa, ia) = a.cols[0].lookup(i);
            let (pb, ib) = b.cols[0].lookup(j);
            if pa.class != Class::Null && pb.class != Class::Null {
                let o = pa.body(ia).cmp(pb.body(ib));
                if o != Ordering::Equal {
                    return if prefixer.desc { o.reverse() } else { o };
                }
            }
        }
        // Equal prefixes of other classes are equal keys.
        self.compare_from(1, a, i, b, j)
    }
}

impl Prefix {
    /// 0 for a null sorted first, 1 for a value, 2 for a null sorted
    /// last: rows of different ranks compare as their ranks do.
    pub fn rank(&self) -> u8 {
        self.rank
    }

    /// Bits that order the values of rank 1 as their prefixes do.
    pub fn bits(&self) -> u64 {
        self.bits
    }
}

impl Prefixer {
    /// The prefix of row `i` of `keys`.
    pub fn prefix(&self, keys: &SortKeys, i: u32) -> Prefix {
        let (p, slot) = keys.cols[0].lookup(i);
        if p.class == Class::Null {
            // Descending swaps the rows compared, so a null that compares
            // as the maximum sorts first.
            let first = self.nulls_max == self.desc;
            return Prefix {
                rank: if first { 0 } else { 2 },
                bits: 0,
            };
        }
        let s = slot as usize;
        let bits = match p.class {
            Class::Int => (p.ints()[s] as u64) ^ (1 << 63),
            Class::Uint => p.uints()[s],
            Class::Float => float_bits(p.floats()[s]),
            Class::Bool => u64::from(p.bools[s]),
            _ => {
                let body = p.body(slot);
                let mut b = [0u8; 8];
                let n = body.len().min(8);
                b[..n].copy_from_slice(&body[..n]);
                u64::from_be_bytes(b)
            }
        };
        Prefix {
            rank: 1,
            bits: if self.desc { !bits } else { bits },
        }
    }
}

/// Bits of `f` that order as [`compare_floats`] orders floats: -0 equals
/// 0, and NaNs equal each other and follow all other floats.
fn float_bits(f: f64) -> u64 {
    if f.is_nan() {
        return u64::MAX;
    }
    let bits = if f == 0.0 { 0 } else { f.to_bits() };
    if bits >> 63 == 1 {
        !bits
    } else {
        bits | 1 << 63
    }
}

/// The values of a sort key for the rows of a vector as parts of a single
/// type each, so lookup maps a row to its part and slot (Go's `sortCol`).
struct SortCol {
    parts: Vec<SortPart>,
    /// Empty if all rows are in `parts[0]`.
    tags: Vec<u32>,
    /// The slot in `parts[tags[i]]` of row `i`.
    forward: Vec<u32>,
}

impl SortCol {
    fn new(sctx: &superdb::Context, vec: &Any, opt: ApplyOpt) -> SortCol {
        // Rip unions, and supers unless `opt` keeps them, so each part has a single, concrete type.
        // The result is a Dynamic whose values are flat or a single flat
        // vector.
        let vec = apply_all(opt, |vecs| vecs[0].clone(), vec![vec.clone()]);
        if let Any::Dynamic(d) = &vec {
            return SortCol {
                parts: d.values.iter().map(|v| SortPart::new(sctx, v)).collect(),
                tags: d.tags.clone(),
                forward: d.forward_tag_map().to_vec(),
            };
        }
        SortCol {
            parts: vec![SortPart::new(sctx, &vec)],
            tags: Vec::new(),
            forward: Vec::new(),
        }
    }

    fn mem_size(&self) -> usize {
        (self.tags.capacity() + self.forward.capacity()) * 4
            + self.parts.iter().map(SortPart::mem_size).sum::<usize>()
    }

    fn lookup(&self, i: u32) -> (&SortPart, u32) {
        if self.tags.is_empty() {
            return (&self.parts[0], i);
        }
        (
            &self.parts[self.tags[i as usize] as usize],
            self.forward[i as usize],
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Null,
    Int,
    Uint,
    Float,
    Bool,
    /// Bytes and strings, compared by their bodies.
    Body,
    Other,
}

/// The values of a vector of a single type in the form in which they're
/// compared (Go's `sortPart`).
struct SortPart {
    vec: Any,
    /// The underlying type of `vec`.
    typ: Type,
    class: Class,
    /// Values of class Other compare as their bodies do, bytewise.
    bytewise: bool,
    ints: Vec<i64>,
    uints: Vec<u64>,
    floats: Vec<f64>,
    bools: Vec<bool>,
    /// The numbers, bytes or strings are those of `vec`, a flat vector of
    /// them, rather than copies in `ints`, `uints`, `floats` or `bodies`.
    in_vec: bool,
    /// The bodies of bytes and strings, one after another, and where each
    /// ends.
    bodies: Vec<u8>,
    ends: Vec<usize>,
}

impl SortPart {
    fn new(sctx: &superdb::Context, vec: &Any) -> SortPart {
        let vec = under(vec).clone();
        let typ = vec.typ().under().clone();
        // Keys are compared by the IDs of their types, but the values in a
        // super value have types of its context, which may be another one
        // (e.g., that of a vector builder).
        let typ = sctx.translate_type(&typ).unwrap_or(typ);
        let id = typ.id();
        let n = vec.len();
        let mut p = SortPart {
            vec,
            typ,
            class: Class::Other,
            bytewise: false,
            ints: Vec::new(),
            uints: Vec::new(),
            floats: Vec::new(),
            bools: Vec::new(),
            in_vec: false,
            bodies: Vec::new(),
            ends: Vec::new(),
        };
        let vec = &p.vec;
        if id == Type::NULL.id() {
            p.class = Class::Null;
        } else if is_float(id) {
            p.class = Class::Float;
            if matches!(vec, Any::Float(_)) {
                p.in_vec = true;
            } else {
                p.floats = (0..n).map(|i| float_value(vec, i)).collect();
            }
        } else if is_signed(id) && id != Primitive::Int128.id() {
            p.class = Class::Int;
            if matches!(vec, Any::Int(_)) {
                p.in_vec = true;
            } else {
                p.ints = (0..n).map(|i| int_value(vec, i)).collect();
            }
        } else if is_unsigned(id) && id != Primitive::Uint128.id() {
            p.class = Class::Uint;
            if matches!(vec, Any::Uint(_)) {
                p.in_vec = true;
            } else {
                p.uints = (0..n).map(|i| uint_value(vec, i)).collect();
            }
        } else if id == Type::BOOL.id() {
            p.class = Class::Bool;
            p.bools = (0..n).map(|i| bool_value(vec, i)).collect();
        } else {
            // Bytes and strings, and the bodies of values of other types,
            // which are compared often in a sort, so they're read once.
            if id == Type::BYTES.id() || id == Type::STRING.id() {
                p.class = Class::Body;
                if matches!(vec, Any::String(_) | Any::Bytes(_)) {
                    p.in_vec = true;
                    return p;
                }
            } else {
                p.bytewise = compares_bytewise(&p.typ);
            }
            let mut b = Builder::new();
            p.ends.reserve(n as usize);
            for i in 0..n {
                p.bodies.extend_from_slice(value_at(&mut b, vec, i).1);
                p.ends.push(p.bodies.len());
            }
        }
        p
    }

    fn body(&self, slot: u32) -> &[u8] {
        if self.in_vec {
            return match &self.vec {
                Any::String(v) => v.table().bytes(slot),
                Any::Bytes(v) => v.table().bytes(slot),
                _ => unreachable!("bodies in a vector of bytes or strings"),
            };
        }
        let slot = slot as usize;
        let start = if slot == 0 { 0 } else { self.ends[slot - 1] };
        &self.bodies[start..self.ends[slot]]
    }

    /// The bytes of memory the part's own copies of keys take, and, if
    /// its bodies are those of its vector, the vector's (which the vector
    /// a key is evaluated from may share, as for a key that's a field).
    fn mem_size(&self) -> usize {
        let in_vec = if self.in_vec { self.vec.heap_size() } else { 0 };
        in_vec
            + self.ints.capacity() * 8
            + self.uints.capacity() * 8
            + self.floats.capacity() * 8
            + self.bools.capacity()
            + self.bodies.capacity()
            + self.ends.capacity() * size_of::<usize>()
    }

    fn ints(&self) -> &[i64] {
        match &self.vec {
            Any::Int(v) if self.in_vec => &v.values,
            _ => &self.ints,
        }
    }

    fn uints(&self) -> &[u64] {
        match &self.vec {
            Any::Uint(v) if self.in_vec => &v.values,
            _ => &self.uints,
        }
    }

    fn floats(&self) -> &[f64] {
        match &self.vec {
            Any::Float(v) if self.in_vec => &v.values,
            _ => &self.floats,
        }
    }

    fn is_number(&self) -> bool {
        matches!(self.class, Class::Int | Class::Uint | Class::Float)
    }

    fn float(&self, slot: u32) -> f64 {
        let slot = slot as usize;
        match self.class {
            Class::Int => self.ints()[slot] as f64,
            Class::Uint => self.uints()[slot] as f64,
            _ => self.floats()[slot],
        }
    }
}

/// Reports whether [`compare_values`] compares two values of type `typ`,
/// an underlying type of class Other, as their bodies compare bytewise:
/// true of all but numbers, IPs, nets, types and arrays and sets.
fn compares_bytewise(typ: &Type) -> bool {
    use superdb_vector::types::{TypeView, view};
    let id = typ.id();
    if crate::expr::coerce::is_number(id)
        || id == Type::IP.id()
        || id == Type::NET.id()
        || id == Type::TYPE.id()
    {
        return false;
    }
    !matches!(view(typ), TypeView::Array(_) | TypeView::Set(_))
}

/// Go's `compareNumbers`: compares numbers of any types as
/// `samexpr.Comparator` does.
fn compare_numbers(a: &SortPart, i: u32, b: &SortPart, j: u32) -> Ordering {
    let (iu, ju) = (i as usize, j as usize);
    match (a.class, b.class) {
        (Class::Float, _) | (_, Class::Float) => compare_floats(a.float(i), b.float(j)),
        (Class::Int, Class::Int) => a.ints()[iu].cmp(&b.ints()[ju]),
        (Class::Int, _) => match a.ints()[iu] {
            av if av < 0 => Ordering::Less,
            av => (av as u64).cmp(&b.uints()[ju]),
        },
        (_, Class::Int) => match b.ints()[ju] {
            bv if bv < 0 => Ordering::Greater,
            bv => a.uints()[iu].cmp(&(bv as u64)),
        },
        _ => a.uints()[iu].cmp(&b.uints()[ju]),
    }
}
