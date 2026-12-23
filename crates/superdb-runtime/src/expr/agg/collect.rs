//! The collect and array_agg aggregate functions (Go's
//! `runtime/expr/agg/collect.go`).

use std::sync::Arc;

use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::vbuild::DynamicBuilder;
use superdb_vector::{APPLY_NONE, APPLY_RIP_UNIONS, Any, Dynamic, Kind, Named, apply, pick};

use super::{AggFunc, build_arrays, expand_container, pick_slice};
use crate::context::Context;
use crate::error::Result;
use crate::expr::{Evaluator, SuperDefuse, catch};

/// Gathers the values of each group into an array (Go's `collect`).
/// Values are appended in arrival order along with their groups and are
/// sorted into per-group arrays by `result`.
pub struct Collect {
    rctx: Arc<Context>,
    defuse: SuperDefuse,
    n: u32,
    groups: Vec<u32>,
    builder: DynamicBuilder,
    /// Set for array_agg, which returns null rather than an empty array
    /// for a group with no values.
    null_if_empty: bool,
}

impl Collect {
    /// Go's `newCollect` or, if `null_if_empty`, `newArrayAgg`.
    pub fn new(rctx: &Arc<Context>, null_if_empty: bool) -> Collect {
        Collect {
            rctx: rctx.clone(),
            defuse: SuperDefuse::new(rctx),
            n: 0,
            groups: Vec::new(),
            builder: DynamicBuilder::new(),
            null_if_empty,
        }
    }

    /// The values Go's collect keeps of `vec`: union values stay intact
    /// (so the collected array's element type is the union) unless the
    /// union has a missing member, in which case they're ripped into their
    /// members' values, and missing values are errors.
    fn keep(&self, vec: Any) -> Option<Any> {
        let sctx = &self.rctx.sctx;
        apply(
            APPLY_NONE,
            &mut |vecs: &[Any]| {
                if let TypeView::Union(types) = view(vecs[0].typ().under())
                    && !types.contains(&Type::MISSING)
                {
                    return Some(vecs[0].clone());
                }
                apply(
                    APPLY_RIP_UNIONS,
                    &mut |vecs: &[Any]| {
                        Some(catch(sctx, 0, &vecs[0], "collect").unwrap_or_else(|| vecs[0].clone()))
                    },
                    vec![push_union(&vecs[0])],
                )
            },
            vec![vec],
        )
    }
}

/// `vec` with a constant, dict or view of a union vector (under named
/// vectors) pushed into the union, so that `APPLY_RIP_UNIONS` rips it.
/// Go's Apply rips only a union under named vectors, so a constant union
/// with a missing member would keep its missing values (no query is known
/// to make one).
fn push_union(vec: &Any) -> Any {
    match vec {
        Any::Named(n) => Named::new(n.typ.clone(), push_union(&n.any)).into(),
        Any::Const(c) if vec.kind() == Kind::Union => {
            push_union(&pick(&c.any, &vec![0; vec.len() as usize]))
        }
        Any::Dict(d) if vec.kind() == Kind::Union => {
            let index: Vec<u32> = d.index.iter().map(|&i| u32::from(i)).collect();
            push_union(&pick(&d.any, &index))
        }
        Any::View(v) if vec.kind() == Kind::Union => push_union(&pick(&v.any, &v.index)),
        _ => vec.clone(),
    }
}

/// `d` without its empty vectors (see `consume`).
fn drop_empties(d: &Dynamic) -> Any {
    let mut remap = vec![0u32; d.values.len()];
    let mut values = Vec::new();
    for (i, v) in d.values.iter().enumerate() {
        if !v.is_empty() {
            remap[i] = values.len() as u32;
            values.push(v.clone());
        }
    }
    if values.len() == 1 {
        return values.pop().unwrap();
    }
    let tags = d.tags.iter().map(|&t| remap[t as usize]).collect();
    Dynamic::new(tags, values).into()
}

impl AggFunc for Collect {
    fn no_rip(&self) -> bool {
        true
    }

    fn order_sensitive(&self) -> bool {
        true
    }

    fn resize(&mut self, n: u32) {
        self.n = n;
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        let vec = self.defuse.eval(vec);
        let Some(vec) = self.keep(vec) else {
            return;
        };
        if vec.kind() == Kind::None || vec.is_empty() {
            // The builder would give an empty vector a type of its own,
            // which would make the values a Dynamic and so flatten their
            // unions (Go's would), as if a value of that type had come.
            return;
        }
        let vec = match &vec {
            Any::Dynamic(d) if d.values.iter().any(Any::is_empty) => drop_empties(d),
            _ => vec,
        };
        if let Any::Dynamic(d) = &vec {
            // Drop none values (e.g., from a filter clause), keeping the
            // remaining values in order.
            let index: Vec<u32> = (0..d.tags.len() as u32)
                .filter(|&slot| d.values[d.tags[slot as usize] as usize].kind() != Kind::None)
                .collect();
            if index.is_empty() {
                return;
            }
            if index.len() < d.tags.len() {
                self.groups.extend(pick_slice(groups, &index));
                self.builder.write(&pick(&vec, &index));
                return;
            }
        }
        self.groups.extend_from_slice(groups);
        self.builder.write(&vec);
    }

    fn consume_as_partial(&mut self, groups: &[u32], partial: &Any) -> Result<()> {
        if partial.kind() == Kind::Null {
            return Ok(());
        }
        let (groups, vals) = expand_container(groups, partial)?;
        self.consume(&groups, &vals);
        Ok(())
    }

    fn result(&mut self, rctx: &Context) -> Any {
        let vals = self.builder.build();
        build_arrays(rctx, self.n, &self.groups, &vals, self.null_if_empty)
    }

    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        let vals = self.builder.build();
        build_arrays(rctx, self.n, &self.groups, &vals, false)
    }
}
