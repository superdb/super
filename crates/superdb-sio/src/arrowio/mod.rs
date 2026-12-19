//! Arrow IPC stream input and output (Go's `sio/arrowio`), and the
//! mapping between Arrow and super-structured data that the Parquet
//! reader and writer share.
//!
//! Go's reader builds a value at a time from each record batch; this one
//! builds a vector per batch ([`tovec`]).  Go's writer appends a value at
//! a time to arrow-go's builders and writes a record batch of each 1024
//! values; this one makes Arrow arrays from each vector pushed
//! ([`fromvec`]) and writes the same batches.  Arrays come from arrow-rs.

mod fromvec;
mod gather;
pub(crate) mod reader;
pub(crate) mod tovec;
pub(crate) mod types;
pub(crate) mod writer;

pub use reader::Reader;
pub use writer::Writer;
