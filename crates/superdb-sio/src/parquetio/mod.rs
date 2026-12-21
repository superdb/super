//! Parquet input and output (Go's `sio/parquetio`), by way of Arrow (see
//! [`crate::arrowio`]) with arrow-rs's Parquet reader and writer.

mod reader;
mod writer;

pub use reader::Reader;
pub use writer::{Writer, new_writer};
