//! The Rust client against Go's service (see `common/service.rs`),
//! started from `$SUPER` (the pinned Go `super`).  Without `$SUPER` it
//! checks nothing.

#[path = "common/service.rs"]
mod service;

#[test]
fn database_calls_against_go_service() {
    let Some(go) = service::go_super() else {
        return;
    };
    service::database_calls(&go, &go);
}

#[test]
fn events_from_go_service() {
    let Some(go) = service::go_super() else {
        return;
    };
    service::events(&go, &go);
}

#[test]
fn query_stream_is_incremental() {
    let Some(go) = service::go_super() else {
        return;
    };
    service::query_stream_is_incremental(&go, &go);
}
