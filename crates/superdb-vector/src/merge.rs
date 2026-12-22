//! Merging the vectors of a dynamic that have the same type (Go's
//! `vector/vbuild/merge.go`), by writing them into a [`crate::vbuild`]
//! builder of their type.

use crate::Any;
pub use crate::vbuild::merge;

/// Go's `mergeSameTypes` (in `runtime/expr/superdefuse.go`): a Dynamic
/// with its vectors of the same type merged (Go's
/// `MergeSameTypesInDynamic`), or any other vector unchanged.
pub fn merge_same_types(vec: &Any) -> Any {
    match vec {
        Any::Dynamic(d) => crate::vbuild::merge_same_types_in_dynamic(d),
        _ => vec.clone(),
    }
}
