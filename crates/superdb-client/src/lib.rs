//! SuperDB's HTTP API types and client (P4-9; not yet ported).
//!
//! This crate will hold the port of Go's `api` (the request and response
//! types the service and client exchange, with their `super:` field names,
//! and the MIME types), `api/client` (a synchronous HTTP client on `ureq`,
//! with auth0 device-code login and its token store), and `api/queryio`
//! and `sio/dbio` (query results streamed as BSUP or JSON with channel
//! control messages).  The client implements
//! `superdb_db::database::Database` for a database attached by URL
//! (`super db -attach http://...`), so the CLI runs the same code against
//! a local lake and a remote service.  It stays free of tokio (P4-PLAN.md,
//! decision 2).  The API types are shared with `superdb-service`.
