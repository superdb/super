//! Go's `PredicateWalk` in `runtime/expr/logic.go`, which applies a
//! predicate to a value and, recursively, to the values inside the
//! containers of another (as `in` and `cidr_match` do).

use superdb_vector::scode::Builder;
use superdb_vector::types::{Primitive, Type};
use superdb_vector::{
    APPLY_RIP_UNIONS, Any, Bool, Const, Dict, Kind, Null, bool_value, combine as combine_vec,
    deunion, new_value_builder, pick, reverse_pick, under, under_option, value_at,
};

use super::apply_all;
use super::logic::eval_or;
use crate::vhash;

/// Go's `PredicateWalk`.  The predicate `P` is a plain function or, for
/// one that keeps state (such as the comparison of the in operator), a
/// boxed closure.
pub struct PredicateWalk<P = fn(&[Any]) -> Any> {
    sctx: superdb::Context,
    pred: P,
    /// The hash sets of constant lists (see [`PredicateWalk::const_list_set`]).
    sets: Vec<ListEntry>,
}

impl<P: FnMut(&[Any]) -> Any> PredicateWalk<P> {
    /// Go's `NewPredicateWalk`.
    pub fn new(sctx: &superdb::Context, pred: P) -> PredicateWalk<P> {
        PredicateWalk {
            sctx: sctx.clone(),
            pred,
            sets: Vec::new(),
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
            Any::Const(c) => {
                let list = match &c.any {
                    Any::Array(a) => Some((&a.values, &a.offsets)),
                    Any::Set(s) => Some((&s.values, &s.offsets)),
                    _ => None,
                };
                if let Some((values, offsets)) = list
                    && let Some(vec) = self.contains(values, offsets, None, lhs)
                {
                    return eval_or(sctx, out, vec);
                }
                self.eval_rhs_const(out, lhs, &c.any)
            }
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
                if let Some(vec) = self.contains(&a.values, &a.offsets, index, lhs) {
                    return eval_or(sctx, out, vec);
                }
                let v = self.eval_for_list(lhs, &a.values, &a.offsets, index);
                eval_or(sctx, out, v)
            }
            Any::Set(s) => {
                if let Some(vec) = self.contains(&s.values, &s.offsets, index, lhs) {
                    return eval_or(sctx, out, vec);
                }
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

    /// Whether each value of `lhs` is in the list that every row of a
    /// list vector (with `values`, `offsets` and an optional view `index`)
    /// holds, found with the list's hash set (see
    /// [`PredicateWalk::const_list_set`]), or `None` if the list isn't
    /// the same for every row, isn't suited to a hash set, or `lhs` isn't
    /// of its element type, in which case the list is searched as usual.
    fn contains(
        &mut self,
        values: &Any,
        offsets: &[u32],
        index: Option<&[u32]>,
        lhs: &Any,
    ) -> Option<Any> {
        self.const_list_set(values, offsets, index, lhs.len())?
            .contains(lhs)
    }

    /// Go's `constListSet`: the hash set of the elements of a list if
    /// every one of the `n` rows of a list vector (with `values`, `offsets`
    /// and an optional view `index`) is that list, as when the result of
    /// an uncorrelated subquery is picked for each row, and if the
    /// elements are suited to a hash set (see [`HashSet::new`]).  The set
    /// is computed once for each list and cached.  Since building a set
    /// costs more than searching the list once, a list searched for a
    /// single row is searched as usual the first time it's seen, as for a
    /// correlated subquery evaluated a row at a time, and a set is built
    /// only if it's seen again.
    fn const_list_set(
        &mut self,
        values: &Any,
        offsets: &[u32],
        index: Option<&[u32]>,
        n: u32,
    ) -> Option<&mut HashSet> {
        if n == 0 {
            return None;
        }
        let slot = match index {
            Some(index) => {
                let slot = index[0];
                if index[..n as usize].iter().any(|i| *i != slot) {
                    return None;
                }
                slot as usize
            }
            None if offsets.len() != 2 => return None,
            None => 0,
        };
        // The cache holds the values vector, so its address isn't reused
        // while it's a key.
        let id = vec_id(values)?;
        let (start, end) = (offsets[slot], offsets[slot + 1]);
        let k = match self
            .sets
            .iter()
            .position(|e| e.id == id && e.start == start && e.end == end)
        {
            Some(k) => k,
            None => {
                if self.sets.len() > 16 {
                    self.sets.clear();
                }
                self.sets.push(ListEntry {
                    values: values.clone(),
                    id,
                    start,
                    end,
                    set: None,
                    built: false,
                });
                if n == 1 {
                    return None;
                }
                self.sets.len() - 1
            }
        };
        let e = &mut self.sets[k];
        if !e.built {
            e.set = HashSet::new(&e.values, start, end);
            e.built = true;
        }
        e.set.as_mut()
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

/// A cache entry of [`PredicateWalk::const_list_set`] (Go's `listKey` and
/// `listEntry`): the list from `start` to `end` in `values`, whose address
/// is `id`, and its set, which is `None` if the list is unsuited to a hash
/// set or if `built` is false.
struct ListEntry {
    values: Any,
    id: usize,
    start: u32,
    end: u32,
    set: Option<HashSet>,
    built: bool,
}

/// The address of the vector `vec` holds, which identifies it while it's
/// held, or `None` for a vector with no allocation of its own.
fn vec_id(vec: &Any) -> Option<usize> {
    fn p<T>(a: &std::sync::Arc<T>) -> Option<usize> {
        Some(std::sync::Arc::as_ptr(a).addr())
    }
    match vec {
        Any::Int(a) => p(a),
        Any::Uint(a) => p(a),
        Any::Float(a) => p(a),
        Any::Bool(a) => p(a),
        Any::Bytes(a) => p(a),
        Any::String(a) => p(a),
        Any::Ip(a) => p(a),
        Any::Net(a) => p(a),
        Any::Uuid(a) => p(a),
        Any::TypeValue(a) => p(a),
        Any::Enum(a) => p(a),
        Any::Empty(a) => p(a),
        Any::TypeOnly(a) => p(a),
        Any::Record(a) => p(a),
        Any::Array(a) => p(a),
        Any::Set(a) => p(a),
        Any::Map(a) => p(a),
        Any::Union(a) => p(a),
        Any::Dynamic(a) => p(a),
        Any::Error(a) => p(a),
        Any::Named(a) => p(a),
        Any::Super(a) => p(a),
        Any::Option(a) => p(a),
        Any::Const(a) => p(a),
        Any::Dict(a) => p(a),
        Any::View(a) => p(a),
        Any::NoRip(a) => p(a),
        Any::Labeled(a) => p(a),
        Any::Control(a) => p(a),
        Any::Null(_) | Any::Missing(_) | Any::None(_) => None,
    }
}

/// Go's `hashSet`: the set of the elements of a list whose elements all
/// have one type whose values are equal (as `==` compares them) only if
/// [`vhash::Table`] keys them as equal.
struct HashSet {
    typ: Type,
    table: vhash::Table,
}

impl HashSet {
    /// Go's `newHashSet`: the set of the elements of `values` from `start`
    /// to `end`, or `None` if they're unsuited to a hash set, i.e., if
    /// they're not all of one hashable type (see [`hashable`]).  An empty
    /// list isn't suited since its element type isn't known.
    fn new(values: &Any, start: u32, end: u32) -> Option<HashSet> {
        if start == end || matches!(values, Any::Dynamic(_)) {
            return None;
        }
        let values = under_vec(values);
        let typ = values.typ();
        if !hashable(&typ) {
            return None;
        }
        let index: Vec<u32> = (start..end).collect();
        let mut table = vhash::Table::new(vec![typ.clone()]);
        table.find_or_insert(&[pick(&values, &index)]).ok()?;
        Some(HashSet { typ, table })
    }

    /// Go's `contains`: a bool vector telling whether each value of `lhs`
    /// is in the set, or `None` if `lhs`'s type isn't that of the set's
    /// elements (e.g., for values that compare equal across types), in
    /// which case the caller searches the list as usual.
    fn contains(&mut self, lhs: &Any) -> Option<Any> {
        if *lhs.typ().under() != self.typ {
            return None;
        }
        let lhs = under_vec(lhs);
        let mut out = Bool::new_false(lhs.len());
        for (slot, id) in self.table.find(&[lhs]).ok()?.into_iter().enumerate() {
            if id != vhash::MISS {
                out.bits.set(slot as u32);
            }
        }
        Some(out.into())
    }
}

/// Go's `underVec`: `vec` with any named or ref type removed, including
/// from the value held by a constant or dictionary vector, so its type is
/// that of its values.
fn under_vec(vec: &Any) -> Any {
    let vec = under(vec);
    match vec {
        Any::Const(c) if matches!(c.any, Any::Named(_)) => {
            Const::new(under(&c.any).clone(), vec.len()).into()
        }
        Any::Dict(d) if matches!(d.any, Any::Named(_)) => {
            Dict::new(under(&d.any).clone(), d.index.clone(), d.counts.clone()).into()
        }
        _ => vec.clone(),
    }
}

/// Go's `hashable`: whether two values of type `typ` are equal (as `==`
/// compares them) only if [`vhash::Table`] keys them as equal.  That's not
/// so for floats (e.g., 0.0 == -0.0 but NaN != NaN), nulls, or IP
/// addresses and networks (e.g., an IPv4 address equals its IPv4-mapped
/// IPv6 address).
pub fn hashable(typ: &Type) -> bool {
    use Primitive as P;
    matches!(
        typ,
        Type::Primitive(
            P::Uint8
                | P::Uint16
                | P::Uint32
                | P::Uint64
                | P::Int8
                | P::Int16
                | P::Int32
                | P::Int64
                | P::Duration
                | P::Timestamp
                | P::Bool
                | P::Bytes
                | P::String
                | P::Type
        )
    )
}
