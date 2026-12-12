//! Developer tasks for the super port, run as `cargo xtask <task>`.
//!
//! The only task so far is `ztest`, which runs the ztests of a super
//! tree against a `super` binary.  See PORT.md, "Testing".

pub mod cleanup;
pub mod cli;
pub mod runner;
pub mod ztest;
