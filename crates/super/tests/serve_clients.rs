//! Clients against the Rust `super db serve`: the Rust client's every
//! `Database` call, events and streaming, checked with Go's CLI, as
//! superdb-client's `go_service.rs` does against Go's service (see
//! `common/service.rs` there).  Without `$SUPER` (the pinned Go `super`)
//! it checks nothing.

use std::path::Path;

#[path = "../../superdb-client/tests/common/service.rs"]
mod service;

fn rust_super() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_super"))
}

#[test]
fn database_calls_against_rust_service() {
    let Some(go) = service::go_super() else {
        return;
    };
    service::database_calls(&go, rust_super());
}

#[test]
fn events_from_rust_service() {
    let Some(go) = service::go_super() else {
        return;
    };
    service::events(&go, rust_super());
}

#[test]
fn query_stream_is_incremental_from_rust_service() {
    let Some(go) = service::go_super() else {
        return;
    };
    service::query_stream_is_incremental(&go, rust_super());
}
