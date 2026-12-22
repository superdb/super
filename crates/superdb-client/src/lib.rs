//! SuperDB's HTTP API types and client.
//!
//! This crate ports Go's `api` (the request and response types the
//! service and client exchange, and the MIME types; see [`api`]),
//! `api/client` (a synchronous HTTP client on `ureq`, [`Connection`],
//! with auth0 device-code login and its token store in [`auth0`]), and
//! `api/queryio` and `sio/dbio` (query results streamed as BSUP with
//! channel control messages, [`queryio`], and the `db` output format,
//! [`dbio`]).
//!
//! [`Connection`] implements [`superdb_db::database::Database`] for a
//! database attached by URL (`super db -attach http://...`), so the CLI
//! runs the same code against a local lake and a remote service.  It
//! stays free of tokio (P4-PLAN.md, decision 2).  The API types and
//! [`queryio::Writer`] are shared with `superdb-service`.

pub mod api;
pub mod auth0;
mod client;
pub mod dbio;
mod error;
pub mod queryio;
#[cfg(test)]
mod testserver;

pub use client::{
    Body, Connection, DEFAULT_PORT, Event, EventsClient, Request, Response, Result, parse_id,
    url_path,
};
pub use error::{Error, ErrorResponse, ResponseError};
