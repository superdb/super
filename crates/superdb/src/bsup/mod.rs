//! Reading and writing BSUP files.
//!
//! A BSUP file is a sequence of super frames, each a sequence of frames
//! followed by a super footer.  A frame holds values either in rows (row
//! frames) or as vectors (column frames).  The [`Reader`] reads both kinds
//! and the [`Writer`] writes either (see [`WriterOptions::column_frames`]).
//! See the [BSUP specification].
//!
//! [BSUP specification]: https://superdb.org/docs/formats/bsup

mod column;
mod colwriter;
mod frame;
mod intcomp;
mod lz4;
mod raw;
mod reader;
mod writer;
mod zonemap;

pub use frame::{
    is_complex_id, new_zone_map_frame, typedef, ColFrame, ColumnHeader, Frame, FrameIter, Header,
    LocatorReader, OffsetsSeekable, ReadAt, ReadAtReader, RowFrame, RowHeader, Section, SeekReadAt,
    Seekable, Segment, Stream, SuperFooter, TypeDefReader, COMPRESSION_LZ4, COMPRESSION_NONE,
    KIND_CONST, KIND_DICT, KIND_NONE, KIND_PLAIN, MAX_LOCATOR_DEPTH,
};
pub use raw::{RawFrame, RawReader};
pub use reader::{Item, Reader};
pub use writer::{Writer, WriterOptions};
pub use zonemap::{bounds_cover, bounds_cover_all, compare_floats, compare_nets, ZoneMaps};

/// Go's `compressBuffer`: `src` compressed with LZ4 if that makes it
/// smaller, or `None`.
pub fn compress_buffer(src: &[u8]) -> Option<Vec<u8>> {
    lz4::compress(src)
}

/// Encodes a segment of unsigned 32-bit integers (Go's
/// `intcomp.CompressUint32`).
pub fn compress_uint32s(vals: &[u32]) -> Vec<u8> {
    intcomp::compress_uint32s(vals)
}

/// Encodes a segment of unsigned 64-bit integers (Go's
/// `intcomp.CompressUint64`).
pub fn compress_uint64s(vals: &[u64]) -> Vec<u8> {
    intcomp::compress_uint64s(vals)
}

/// Encodes a segment of signed 64-bit integers, given as their bits (Go's
/// `intcomp.CompressInt64`).
pub fn compress_int64s(bits: &[u64]) -> Vec<u8> {
    intcomp::compress_int64s(bits)
}

pub(crate) const ROW_MAGIC: &[u8; 4] = b"SUPR";
pub(crate) const CONTROL_MAGIC: &[u8; 4] = b"SUPX";
pub(crate) const COLUMN_MAGIC: &[u8; 4] = b"SUPC";
pub(crate) const SUPER_MAGIC: &[u8; 4] = b"SUPS";

/// The size of the header of a row or control frame.
pub const ROW_HEADER_SIZE: usize = 26;
/// The size of the header of a column frame.
pub const COLUMN_HEADER_SIZE: usize = 42;
/// The size of the fixed part of a super footer.
pub const SUPER_FOOTER_SIZE: usize = 38;
/// The size of the trailer of a super footer, which is its size.
pub const SUPER_FOOTER_TRAILER: usize = 8;

/// The major version of BSUP implemented by this crate.
pub const VERSION_MAJOR: u8 = 0;
/// The minor version of BSUP implemented by this crate.
//
// The last major version was 3, in v0.6.0.  A change to the format on main
// makes the major version 0 and takes the next minor version, which isn't
// used again, and a release takes the next major version, with minor
// version 0.
pub const VERSION_MINOR: u16 = 34;

pub(crate) const MAX_FRAME_SIZE: u64 = 2 * 1024 * 1024 * 1024;
pub(crate) const MAX_META_SIZE: u64 = 100 * 1024 * 1024;
/// The largest super frame (the frames a super footer covers) Go reads.
pub(crate) const MAX_SUPER_FRAME_SIZE: u64 = 256 * MAX_FRAME_SIZE;

pub(crate) fn version_bytes() -> [u8; 2] {
    ((u16::from(VERSION_MAJOR) << 10) | VERSION_MINOR).to_le_bytes()
}

/// Returns the major and minor version of the BSUP `b` if it's one this
/// crate can't read, by its first frame.
pub fn incompatible_version(b: &[u8]) -> Option<(u8, u16)> {
    let magic: [u8; 4] = b.get(..4)?.try_into().ok()?;
    let version = [*b.get(4)?, *b.get(5)?];
    if ![*ROW_MAGIC, *CONTROL_MAGIC, *COLUMN_MAGIC].contains(&magic)
        || check_version(version).is_ok()
    {
        return None;
    }
    let v = u16::from_le_bytes(version);
    Some(((v >> 10) as u8, v & 0x3ff))
}

pub(crate) fn check_version(b: [u8; 2]) -> crate::Result<()> {
    let v = u16::from_le_bytes(b);
    let (major, minor) = ((v >> 10) as u8, v & 0x3ff);
    if major != VERSION_MAJOR || (VERSION_MAJOR == 0 && minor != VERSION_MINOR) {
        return Err(crate::Error::Unsupported(format!(
            "BSUP version {major}.{minor} (this crate reads version {VERSION_MAJOR}.{VERSION_MINOR})"
        )));
    }
    Ok(())
}

pub(crate) fn le64(b: &[u8]) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[..8]);
    u64::from_le_bytes(a)
}

pub(crate) fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(major: u16, minor: u16) -> [u8; 2] {
        ((major << 10) | minor).to_le_bytes()
    }

    #[test]
    fn versions() {
        assert_eq!(version_bytes(), bytes(0, 34));
        assert!(check_version(bytes(0, 34)).is_ok());
        // A development version is compatible with no other.
        assert!(check_version(bytes(0, 33)).is_err());
        assert!(check_version(bytes(0, 35)).is_err());
        // The versions of super v0.6.0, v0.5.0 and v0.4.0.
        assert!(check_version(bytes(3, 0)).is_err());
        assert!(check_version(bytes(2, 0)).is_err());
        assert!(check_version(bytes(1, 0)).is_err());
    }
}
