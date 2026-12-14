//! Go's `PredicateWalk` in `runtime/expr/logic.go`, which applies a
//! predicate to a value and, recursively, to the values inside the
//! containers of another (as `in` and `cidr_match` do).

use superdb_vector::scode::Builder;
use superdb_vector::{
    APPLY_RIP_UNIONS, Any, Bool, Const, Kind, Null, bool_value, combine as combine_vec, deunion,
    new_value_builder, pick, reverse_pick, under, under_option, value_at,
};

use super::apply_all;
use super::logic::eval_or;

/// Go's `PredicateWalk`.  The predicate `P` is a plain function or, for
/// one that keeps state (such as the comparison of the in operator), a
/// boxed closure.
pub struct PredicateWalk<P = fn(&[Any]) -> Any> {
    sctx: superdb::Context,
    pred: P,
}

impl<P: FnMut(&[Any]) -> Any> PredicateWalk<P> {
    /// Go's `NewPredicateWalk`.
    pub fn new(sctx: &superdb::Context, pred: P) -> PredicateWalk<P> {
        PredicateWalk {
            sctx: sctx.clone(),
            pred,
        }
    }

    /// Go's `Eval`.
    pub fn eval(&mut self, lhs: &Any, rhs: &Any) -> Any {
        // Recursive through the containers of rhs, which may nest deeply.
        superdb_vector::stack::grow(|| {
            apply_all(
                APPLY_RIP_UNIONS,
                |vecs| self.eval_one(&vecs[0], &vecs[1]),
                vec![lhs.clone(), rhs.clone()],
            )
        })
    }

    fn eval_one(&mut self, lhs: &Any, rhs: &Any) -> Any {
        if rhs.kind() == Kind::Option {
            // The payload of a nested option is searched.
            return self.eval(lhs, &under_option(rhs).any);
        }
        let out = (self.pred)(&[lhs.clone(), rhs.clone()]);
        let mut rhs = under(rhs);
        let mut index = None;
        if let Any::View(view) = rhs {
            rhs = &view.any;
            index = Some(&view.index[..]);
        }
        let sctx = &self.sctx.clone();
        match rhs {
            Any::Const(c) => self.eval_rhs_const(out, lhs, &c.any),
            Any::Record(r) => {
                let mut out = out;
                for vec in &r.fields {
                    let vec = match index {
                        Some(index) => pick(vec, index),
                        None => vec.clone(),
                    };
                    out = eval_or(sctx, out, self.eval(lhs, &vec));
                }
                out
            }
            Any::Array(a) => {
                let v = self.eval_for_list(lhs, &a.values, &a.offsets, index);
                eval_or(sctx, out, v)
            }
            Any::Set(s) => {
                let v = self.eval_for_list(lhs, &s.values, &s.offsets, index);
                eval_or(sctx, out, v)
            }
            Any::Map(m) => {
                let keys = self.eval_for_list(lhs, &m.keys, &m.offsets, index);
                let out = eval_or(sctx, out, keys);
                let vals = self.eval_for_list(lhs, &m.values, &m.offsets, index);
                eval_or(sctx, out, vals)
            }
            // Go panics on a union or error under a view, which picking
            // never makes; picking here is the same.
            Any::Union(_) => {
                let rhs = match index {
                    Some(index) => pick(rhs, index),
                    None => rhs.clone(),
                };
                let v = apply_all(
                    APPLY_RIP_UNIONS,
                    |vecs| self.eval(&vecs[0], &vecs[1]),
                    vec![lhs.clone(), rhs],
                );
                eval_or(sctx, out, v)
            }
            Any::Error(e) => {
                let vals = match index {
                    Some(index) => pick(&e.vals, index),
                    None => e.vals.clone(),
                };
                eval_or(sctx, out, self.eval(lhs, &vals))
            }
            _ => out,
        }
    }

    /// Go's `evalRHSConst`, where `rhs` is the single-row vector held by
    /// a constant, so its elements are exactly the values of that row.
    fn eval_rhs_const(&mut self, mut out: Any, lhs: &Any, rhs: &Any) -> Any {
        let n = lhs.len();
        let elems = match rhs {
            Any::Array(a) => self.elem_consts(&a.values, n),
            Any::Set(s) => self.elem_consts(&s.values, n),
            Any::Map(m) => {
                let mut elems = self.elem_consts(&m.keys, n);
                elems.extend(self.elem_consts(&m.values, n));
                elems
            }
            Any::Record(r) => r
                .fields
                .iter()
                .flat_map(|f| self.elem_consts(f, n))
                .collect(),
            _ => return out,
        };
        for vec in elems {
            let v = self.eval(lhs, &vec);
            out = eval_or(&self.sctx, out, v);
        }
        out
    }

    /// Go's `elemConsts`: a constant of length `n` for each value of
    /// `vec`, holding a fresh single-row vector of the value.
    fn elem_consts(&self, vec: &Any, n: u32) -> Vec<Any> {
        let vec = deunion(vec);
        let mut b = Builder::new();
        (0..vec.len())
            .map(|k| {
                let (typ, body) = value_at(&mut b, &vec, k);
                let mut vb = new_value_builder(&typ);
                vb.write(body);
                Const::new(vb.build(&self.sctx), n).into()
            })
            .collect()
    }

    /// Go's `evalForList`.
    fn eval_for_list(
        &mut self,
        lhs: &Any,
        rhs: &Any,
        offsets: &[u32],
        index: Option<&[u32]>,
    ) -> Any {
        let n = lhs.len();
        let mut trues = Bool::new_false(n);
        let mut nulls = Vec::new();
        for j in 0..n {
            let idx = index.map_or(j, |index| index[j as usize]) as usize;
            let (start, end) = (offsets[idx], offsets[idx + 1]);
            if start == end {
                continue;
            }
            let lhs_index = vec![j; (end - start) as usize];
            let rhs_index: Vec<u32> = (start..end).collect();
            let lhs_view = pick(lhs, &lhs_index);
            let rhs_view = pick(rhs, &rhs_index);
            let vec = self.eval(&lhs_view, &rhs_view);
            if has_true(&vec) {
                trues.bits.set(j);
            } else if has_null(&vec) {
                nulls.push(j);
            }
        }
        combine(&trues.into(), &Null::new(n).into(), &nulls)
    }
}

/// Go's `hasNull`.
fn has_null(vec: &Any) -> bool {
    let mut has = false;
    apply_all(
        APPLY_RIP_UNIONS,
        |vecs| {
            has = has || vecs[0].kind() == Kind::Null;
            vecs[0].clone()
        },
        vec![vec.clone()],
    );
    has
}

/// Go's `hasTrue`.
fn has_true(vec: &Any) -> bool {
    let mut has = false;
    apply_all(
        APPLY_RIP_UNIONS,
        |vecs| {
            let vec = &vecs[0];
            if !has && vec.kind() == Kind::Bool {
                has = (0..vec.len()).any(|i| bool_value(vec, i));
            }
            vec.clone()
        },
        vec![vec.clone()],
    );
    has
}

/// Go's `combine` in `logic.go`: `base` with the slots in `index` taken
/// from `overlay`.
fn combine(base: &Any, overlay: &Any, index: &[u32]) -> Any {
    if index.is_empty() {
        return base.clone();
    }
    if index.len() == overlay.len() as usize {
        return overlay.clone();
    }
    let base = reverse_pick(base, index);
    let overlay = pick(overlay, index);
    combine_vec(&base, index, overlay)
}
