//! Comparing the rows of vectors by sort keys (Go's
//! `runtime/expr/sortcmp.go`).

use std::cmp::Ordering;
use std::sync::Arc;

use superdb_dag::{Nulls, Which};
use superdb_vector::scode::Builder;
use superdb_vector::types::{Primitive, Type};
use superdb_vector::{
    APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, bool_value, float_value, int_value, uint_value, under,
    value_at,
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
            .map(|e| SortCol::new(&defuse.eval(&e.eval.eval(vec))))
            .collect();
        SortKeys { cols }
    }

    /// Compares row `i` of `a` with row `j` of `b` (Go's `Compare`).
    pub fn compare(&self, a: &SortKeys, i: u32, b: &SortKeys, j: u32) -> Ordering {
        for (k, e) in self.exprs.iter().enumerate() {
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
        if aid != bid && !numbers {
            return superdb::compare_types(&a.typ, &b.typ);
        }
        match a.class {
            Class::Bool => return a.bools[i as usize].cmp(&b.bools[j as usize]),
            // Go compares bytes with bytes.Compare and strings with
            // cmp.Compare, both bytewise.
            Class::Body => return a.body(i).cmp(b.body(j)),
            _ => {}
        }
        // Other types, and 128-bit integers compared with other numbers,
        // are uncommon as sort keys so compare them as values.
        let (mut ba, mut bb) = (Builder::new(), Builder::new());
        let (ta, va) = value_at(&mut ba, &a.vec, i);
        let (tb, vb) = value_at(&mut bb, &b.vec, j);
        compare_values((&ta, va), (&tb, vb), nulls_max).cmp(&0)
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
    fn new(vec: &Any) -> SortCol {
        // Rip unions and supers so each part has a single, concrete type.
        // The result is a Dynamic whose values are flat or a single flat
        // vector.
        let vec = apply_all(
            APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
            |vecs| vecs[0].clone(),
            vec![vec.clone()],
        );
        if let Any::Dynamic(d) = &vec {
            return SortCol {
                parts: d.values.iter().map(SortPart::new).collect(),
                tags: d.tags.clone(),
                forward: d.forward_tag_map().to_vec(),
            };
        }
        SortCol {
            parts: vec![SortPart::new(&vec)],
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
    ints: Vec<i64>,
    uints: Vec<u64>,
    floats: Vec<f64>,
    bools: Vec<bool>,
    /// The bodies of bytes and strings, one after another, and where each
    /// ends.
    bodies: Vec<u8>,
    ends: Vec<usize>,
}

impl SortPart {
    fn new(vec: &Any) -> SortPart {
        let vec = under(vec).clone();
        let typ = vec.typ().under().clone();
        let id = typ.id();
        let n = vec.len();
        let mut p = SortPart {
            vec,
            typ,
            class: Class::Other,
            ints: Vec::new(),
            uints: Vec::new(),
            floats: Vec::new(),
            bools: Vec::new(),
            bodies: Vec::new(),
            ends: Vec::new(),
        };
        let vec = &p.vec;
        if id == Type::NULL.id() {
            p.class = Class::Null;
        } else if is_float(id) {
            p.class = Class::Float;
            p.floats = (0..n).map(|i| float_value(vec, i)).collect();
        } else if is_signed(id) && id != Primitive::Int128.id() {
            p.class = Class::Int;
            p.ints = (0..n).map(|i| int_value(vec, i)).collect();
        } else if is_unsigned(id) && id != Primitive::Uint128.id() {
            p.class = Class::Uint;
            p.uints = (0..n).map(|i| uint_value(vec, i)).collect();
        } else if id == Type::BOOL.id() {
            p.class = Class::Bool;
            p.bools = (0..n).map(|i| bool_value(vec, i)).collect();
        } else if id == Type::BYTES.id() || id == Type::STRING.id() {
            p.class = Class::Body;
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
        let slot = slot as usize;
        let start = if slot == 0 { 0 } else { self.ends[slot - 1] };
        &self.bodies[start..self.ends[slot]]
    }

    /// The bytes of memory the part's own copies of keys take.
    fn mem_size(&self) -> usize {
        self.ints.capacity() * 8
            + self.uints.capacity() * 8
            + self.floats.capacity() * 8
            + self.bools.capacity()
            + self.bodies.capacity()
            + self.ends.capacity() * size_of::<usize>()
    }

    fn is_number(&self) -> bool {
        matches!(self.class, Class::Int | Class::Uint | Class::Float)
    }

    fn float(&self, slot: u32) -> f64 {
        let slot = slot as usize;
        match self.class {
            Class::Int => self.ints[slot] as f64,
            Class::Uint => self.uints[slot] as f64,
            _ => self.floats[slot],
        }
    }
}

/// Go's `compareNumbers`: compares numbers of any types as
/// `samexpr.Comparator` does.
fn compare_numbers(a: &SortPart, i: u32, b: &SortPart, j: u32) -> Ordering {
    let (iu, ju) = (i as usize, j as usize);
    match (a.class, b.class) {
        (Class::Float, _) | (_, Class::Float) => compare_floats(a.float(i), b.float(j)),
        (Class::Int, Class::Int) => a.ints[iu].cmp(&b.ints[ju]),
        (Class::Int, _) => match a.ints[iu] {
            av if av < 0 => Ordering::Less,
            av => (av as u64).cmp(&b.uints[ju]),
        },
        (_, Class::Int) => match b.ints[ju] {
            bv if bv < 0 => Ordering::Greater,
            bv => a.uints[iu].cmp(&(bv as u64)),
        },
        _ => a.uints[iu].cmp(&b.uints[ju]),
    }
}
