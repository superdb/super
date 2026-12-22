//! BSUP writers of vectors (Go's `bsup` writers): [`ColumnWriter`] encodes
//! vectors into column frames, built with [`crate::vbuild`] and encoded
//! by the [`encoder`]s, and [`RowWriter`] writes their values into row
//! frames.  (`superdb::bsup` reads BSUP and writes it from values; it
//! can't see vectors.)

pub mod encoder;
mod writer;

pub use writer::{
    ColumnWriter, DEFAULT_FRAME_CAP, EncodedFrame, RowWriter, Writer, WriterOpts, encode_frame,
    new_writer, write_column_frame,
};
