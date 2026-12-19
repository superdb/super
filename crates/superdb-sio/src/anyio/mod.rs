//! Looking up a format's reader or writer by name, and detecting the
//! format of an input (Go's `sio/anyio`).
//!
//! | Rust module | Go source |
//! |-------------|-----------|
//! | `path`      | `sio/sio.go` (`FormatFromPath`), `sio/anyio/file.go` |
//! | `gzip`      | `sio/anyio/gzip.go`, `compress/gzip` |
//! | `input`     | `sio/anyio/{track,recorder,bom}.go` |
//! | `reader`    | `sio/anyio/{reader,lookup}.go` |
//! | `writer`    | `sio/anyio/writer.go` |
//!
//! Inputs are streamed: a reader reads its input as its values are read.
//! Detection reads the start of an input again for each format it tries,
//! by seeking back or, for an input that can't seek, from a record of
//! what it has read (see [`Input`]).

mod gzip;
mod input;
mod path;
mod reader;
mod writer;

pub use gzip::{gunzip, gzip_decoder};
pub use input::{Input, ReadSeek, Source};
pub use path::{format_from_extension, read_format_from_path};
pub use reader::{
    BoxReader, BoxVecReader, Opened, ReaderOpts, default_concurrent_readers, new_reader,
    new_reader_with_format, open,
};
pub use writer::{BoxWriter, NewDefuse, VectorDefuse, WriterOpts, new_writer};
