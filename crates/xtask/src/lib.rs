//! Developer tasks for the super port, run as `cargo xtask <task>`.
//!
//! `ztest` runs the ztests of a super tree and `mdtest` the book's examples,
//! both with a `super` binary.  See PORT.md, "Testing".

pub mod bench;
pub mod cleanup;
pub mod cli;
pub mod mdtest;
pub mod runner;
pub mod s3;
pub mod ztest;
