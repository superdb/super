//! Runtime operators (Go's `runtime/op`).
//!
//! | Module       | Go source                       |
//! |--------------|---------------------------------|
//! | [`aggregate`]| `aggregate/`                    |
//! | [`count`]    | `count.go`                      |
//! | [`filescan`] | `filescan.go`                   |
//! | [`filter`]   | `filter.go`                     |
//! | [`head`]     | `head.go`                       |
//! | [`mux`]      | `mux.go`                        |
//! | [`nones`]    | `nones.go`                      |
//! | [`output`]   | `output.go`                     |
//! | [`tail`]     | `tail.go`                       |
//! | [`values`]   | `values.go`                     |

pub mod aggregate;
pub mod count;
pub mod filescan;
pub mod filter;
pub mod head;
pub mod mux;
pub mod nones;
pub mod output;
pub mod tail;
pub mod values;

pub use count::Count;
pub use filescan::FileScan;
pub use filter::Filter;
pub use head::Head;
pub use mux::{Mux, Outputs};
pub use output::Output;
pub use tail::Tail;
pub use values::Values;
