//! Journals: append-only logs of metadata entries (Go's `db/journal`).
//!
//! A [`Queue`] is the log itself, a directory of numbered BSUP files with
//! `HEAD` and `TAIL` files, and a [`Store`] keeps a key-to-entry table in
//! one, which the table and branch stores use.  A lake's journals are
//! `tables/` at its root and `<table-id>/branches/` for each table.

mod codec;
mod queue;
mod store;

pub(crate) use codec::{Fields, go_type, marshal, marshaler, now, type_name, unnamed};
pub use queue::{Id, LAG, MAX_READ_RETRY, NIL, Queue, Reader};
pub use store::{Action, Constraint, Entry, MAX_RETRIES, Store};

pub(crate) use codec::{from_bsup, to_bsup};

#[cfg(test)]
pub(crate) mod tests;
