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
//! | [`head`]     | `head.go`                       |
//! | [`merge`]    | `merge.go`                      |
//! | [`mux`]      | `mux.go`                        |
//! | [`nones`]    | `nones.go`                      |
//! | [`output`]   | `output.go`                     |
//! | [`router`]   | `router.go`                     |
//! | [`sort`]     | `sort.go`, `sam/op/sort`        |
//! | [`spill`]    | `sam/op/spill`                  |
//! | [`switch`]   | `swtich.go`                     |
//! | [`tail`]     | `tail.go`                       |
//! | [`top`]      | `top.go`                        |
//! | [`values`]   | `values.go`                     |

pub mod aggregate;
pub mod combine;
pub mod count;
pub mod exprswitch;
pub mod filescan;
pub mod filter;
pub mod fork;
pub mod head;
pub mod merge;
pub mod mux;
pub mod nones;
pub mod output;
pub mod router;
pub mod sort;
pub(crate) mod spill;
pub mod switch;
pub mod tail;
#[cfg(test)]
pub(crate) mod testing;
pub mod top;
pub mod values;

pub use combine::Combine;
pub use count::Count;
pub use exprswitch::ExprSwitch;
pub use filescan::FileScan;
pub use filter::Filter;
pub use fork::Fork;
pub use head::Head;
pub use merge::Merge;
pub use mux::{Mux, Outputs};
pub use output::Output;
pub use router::Route;
pub use sort::Sort;
pub use switch::Switch;
pub use tail::Tail;
pub use top::Top;
pub use values::Values;
