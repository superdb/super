//! Clients against `super db serve`: the client's every `Database` call,
//! events and streaming, checked with the CLI (see `common/service.rs`).

use std::path::Path;

#[path = "common/service.rs"]
mod service;

fn rust_super() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_super"))
}

#[test]
fn database_calls() {
    service::database_calls(rust_super());
}

#[test]
fn events() {
    service::events(rust_super());
}

#[test]
fn query_stream_is_incremental() {
    service::query_stream_is_incremental(rust_super());
}
