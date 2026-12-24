//! The filter operator, `where` (Go's `runtime/op/filter.go`).

use superdb_vector::types::Type;
use superdb_vector::{APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Kind, bool_value, pick, under};

use super::vsubquery::Mapped;
use crate::error::Result;
use crate::expr::{BoxEval, apply_all};
use crate::vio::{BoxPuller, Puller};

/// Passes the values for which `expr` is true (Go's `Filter`).
pub struct Filter {
    parent: BoxPuller,
    expr: BoxEval,
}

impl Filter {
    /// Go's `NewFilter`.
    pub fn new(parent: BoxPuller, expr: BoxEval) -> Filter {
        Filter { parent, expr }
    }
}

impl Puller for Filter {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        loop {
            let Some(vec) = self.parent.pull(done)? else {
                return Ok(None);
            };
            let mask = self.expr.eval(&vec);
            if let Some(masked) = apply_mask(&vec, &mask) {
                return Ok(Some(masked));
            }
        }
    }
}

/// Go's `applyMask`: `vec` with only the values where `mask` is true, or
/// `None` if there are none.  Values of `mask` that aren't Booleans are
/// false (so errors are ignored).
pub fn apply_mask(vec: &Any, mask: &Any) -> Option<Any> {
    let index = bool_mask(mask);
    if index.is_empty() {
        return None;
    }
    if index.len() == mask.len() as usize {
        return Some(vec.clone());
    }
    Some(pick(vec, &index))
}

/// The values of `vec` that a [`Filter`] on `expr` passes and their slots
/// (Go's `Filter.Map`), or `None` if it passes none.
pub(super) fn map_filter(expr: &mut BoxEval, vec: Any) -> Option<Mapped> {
    let index = bool_mask(&expr.eval(&vec));
    if index.is_empty() {
        return None;
    }
    if index.len() == vec.len() as usize {
        return Some(Mapped { vec, from: None });
    }
    Some(Mapped {
        vec: pick(&vec, &index),
        from: Some(index),
    })
}

/// The slots of `mask` whose values are true (Go's `BoolMask` in
/// `runtime/expr/conditional.go`, as a sorted list of slots rather than
/// a bitmap; the filter doesn't use its error slots).  Only Boolean
/// vectors and Boolean constants count, after ripping super values and
/// unions.
pub fn bool_mask(mask: &Any) -> Vec<u32> {
    bool_mask_of(mask, None)
}

/// Go's `BoolMask`: the sorted slots of `mask` whose values are true, as
/// [`bool_mask`] gives them, and those whose values are errors.
pub fn bool_mask_with_errors(mask: &Any) -> (Vec<u32>, Vec<u32>) {
    let mut errs = Vec::new();
    let trues = bool_mask_of(mask, Some(&mut errs));
    (trues, errs)
}

fn bool_mask_of(mask: &Any, mut errs: Option<&mut Vec<u32>>) -> Vec<u32> {
    let mask = apply_all(
        APPLY_RIP_SUPERS | APPLY_RIP_UNIONS,
        |vecs| vecs[0].clone(),
        vec![mask.clone()],
    );
    let mut index = Vec::new();
    match &mask {
        Any::Dynamic(d) => {
            let reverse = d.reverse_tag_map();
            for (k, vec) in d.values.iter().enumerate() {
                bool_mask_ridx(Some(&reverse[k]), vec, &mut index, errs.as_deref_mut());
            }
            index.sort_unstable();
            if let Some(errs) = errs {
                errs.sort_unstable();
            }
        }
        vec => bool_mask_ridx(None, vec, &mut index, errs),
    }
    index
}

/// Go's `boolMaskRidx`: adds the true slots of `vec`, mapped through
/// `ridx` if it's given, to `out`, and its error slots to `errs` if it's
/// given.
fn bool_mask_ridx(
    ridx: Option<&[u32]>,
    vec: &Any,
    out: &mut Vec<u32>,
    errs: Option<&mut Vec<u32>>,
) {
    if let Some(errs) = errs
        && vec.kind() == Kind::Error
    {
        match ridx {
            Some(ridx) => errs.extend_from_slice(ridx),
            None => errs.extend(0..vec.len()),
        }
        return;
    }
    // A named bool is a bool.
    match under(vec) {
        Any::Const(c) => {
            if *c.any.typ().under() != Type::BOOL || !bool_value(vec, 0) {
                return;
            }
            match ridx {
                Some(ridx) => out.extend_from_slice(ridx),
                None => out.extend(0..vec.len()),
            }
        }
        Any::Bool(b) => match ridx {
            Some(ridx) => out.extend(
                ridx.iter()
                    .enumerate()
                    .filter(|&(i, _)| b.bits.is_set(i as u32))
                    .map(|(_, &idx)| idx),
            ),
            None => out.extend((0..b.bits.len()).filter(|&i| b.bits.is_set(i))),
        },
        _ => {}
    }
}
