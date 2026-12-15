//! Runtime operators (Go's `runtime/op`).
//!
//! | Module       | Go source                       |
//! |--------------|---------------------------------|
//! | [`aggregate`]| `aggregate/`                    |
//! | [`combine`]  | `combine.go`                    |
//! | [`count`]    | `count.go`                      |
//! | [`exprswitch`] | `exprswitch.go`               |
//! | [`filescan`] | `filescan.go`                   |
//! | [`filter`]   | `filter.go`                     |
//! | [`fork`]     | `fork.go`                       |
//! | [`hashjoin`] | `hashjoin.go`                   |
//! | [`head`]     | `head.go`                       |
//! | [`jointable`]| `jointable.go`                  |
//! | [`materialized`] | `materialized.go`           |
//! | [`merge`]    | `merge.go`                      |
//! | [`mux`]      | `mux.go`                        |
//! | [`nestedloopjoin`] | `nestedloopjoin.go`       |
//! | [`nones`]    | `nones.go`                      |
//! | [`output`]   | `output.go`                     |
//! | [`router`]   | `router.go`                     |
//! | [`sort`]     | `sort.go`, `sam/op/sort`        |
//! | [`spill`]    | `sam/op/spill`                  |
//! | [`subquery`] | `subquery.go`, `cachedsubquery.go` |
//! | [`switch`]   | `swtich.go`                     |
//! | [`tail`]     | `tail.go`                       |
//! | [`top`]      | `top.go`                        |
//! | [`unnest`]   | `unnest.go`                     |
//! | [`values`]   | `values.go`                     |

pub mod aggregate;
pub mod combine;
pub mod count;
pub mod exprswitch;
pub mod filescan;
pub mod filter;
pub mod fork;
pub mod hashjoin;
pub mod head;
#[cfg(test)]
mod join_tests;
pub(crate) mod jointable;
pub mod materialized;
pub mod merge;
pub mod mux;
pub mod nestedloopjoin;
pub mod nones;
pub mod output;
pub mod router;
pub mod sort;
pub(crate) mod spill;
pub mod subquery;
pub mod switch;
pub mod tail;
#[cfg(test)]
pub(crate) mod testing;
pub mod top;
pub mod unnest;
pub mod values;

pub use combine::Combine;
pub use count::Count;
pub use exprswitch::ExprSwitch;
pub use filescan::FileScan;
pub use filter::Filter;
pub use fork::Fork;
pub use hashjoin::HashJoin;
pub use head::Head;
pub use merge::Merge;
pub use mux::{Mux, Outputs};
pub use nestedloopjoin::NestedLoopJoin;
pub use output::Output;
pub use router::Route;
pub use sort::Sort;
pub use subquery::{CachedSubquery, Subquery};
pub use switch::Switch;
pub use tail::Tail;
pub use top::Top;
pub use unnest::Unnest;
pub use values::Values;
