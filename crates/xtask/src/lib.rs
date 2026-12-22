//! Developer tasks for the super port, run as `cargo xtask <task>`.
//!
//! `ztest` runs the ztests of a super tree on the Rust runtime (with Go
//! compiling the queries) or against a `super` binary, and `mdtest` runs
//! the book's examples with a `super` binary.  See PORT.md, "Testing".

pub mod bench;
pub mod cleanup;
pub mod cli;
pub mod import;
pub mod mdtest;
pub mod runner;
pub mod s3;
pub mod ztest;
