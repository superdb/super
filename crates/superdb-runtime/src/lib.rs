//! SuperDB's vectorized query runtime and rungen, which builds the
//! runtime's operators from a compiled DAG.
//!
//! This crate is a port of Go's `runtime` packages and `compiler/rungen`.
//! It follows PORT.md's "Runtime design":
//!
//! * An operator is a [`vio::Puller`], whose `pull(done)` returns the next
//!   batch (a vector) or `None` at end of stream (EOS).  EOS isn't final:
//!   after EOS an operator starts over, as Go's do.  `done` tells upstream
//!   to stop early (how `head` works).  Operators and expressions are
//!   synchronous.
//! * Where Go starts a goroutine, this crate starts a thread, connected by
//!   bounded crossbeam channels: the mux ([`op::Mux`]), and the fan-out
//!   and fan-in operators ([`op::Fork`], [`op::Switch`],
//!   [`op::ExprSwitch`], [`op::Combine`], [`op::Merge`]).
//! * Batches are vectors from `superdb-vector`, shared by `Arc`.
//!
//! | Module          | Go source                                         |
//! |-----------------|---------------------------------------------------|
//! | [`context`]     | `runtime/context.go`                              |
//! | [`vio`]         | `vector/vio/io.go`                                |
//! | [`exec`]        | `runtime/exec` (`Environment`, `Query`)           |
//! | [`expr`]        | `runtime/expr`                                    |
//! | [`op`]          | `runtime/op`                                      |
//! | [`vhash`]      | `vector/vhash`                                    |
//! | [`rungen`]      | `compiler/rungen`                                 |
//!
//! # What's ported
//!
//! This is PORT.md's P1 slice: the operators `values`, `where` (filter),
//! `head`, `tail`, `count`, `pass` and `output`, the null and file scans
//! (reading SUP and JSON), the mux, and the expressions literal, `this`
//! and field access, comparison and the logical operators.  Within them,
//! code paths that need parts of Go's runtime not ported yet (casts
//! between complex types, comparisons of complex values, super-value
//! defusing) don't guess: they report the missing feature through
//! [`context::Context::unsupported`], which fails the query with an error
//! that says so.  rungen likewise rejects operators and expressions it
//! doesn't have yet.

pub mod bsupio;
pub mod context;
pub mod dial;
pub mod error;
pub mod exec;
pub mod expr;
#[cfg(feature = "http")]
pub mod http;
pub mod jsonio;
pub mod op;
pub mod projection;
pub mod rungen;
pub mod search;
pub mod typedjson;
pub mod vhash;
pub mod vio;

pub use context::Context;
pub use error::{Error, Result};
