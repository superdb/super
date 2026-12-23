//! Reading the frames and super footers of a BSUP file as they are (Go's
//! `bsup/raw.go`), for dumping their metadata (`super dev bsup`).

use std::io::Read;

use super::frame::{next_frame_buffer, read_next_header};
use super::{
    ColumnHeader, Header, RowHeader, SuperFooter, COLUMN_HEADER_SIZE, ROW_HEADER_SIZE,
    SUPER_FOOTER_SIZE,
};
use crate::error::Result;

/// A frame or super footer read by a [`RawReader`] (Go's `RawFrame` and
/// its implementations), with its bytes.
pub enum RawFrame {
    /// A column frame (Go's `RawColFrame`).
    Column(ColumnHeader, Vec<u8>),
    /// A row frame or control frame (Go's `RawRowFrame`).
    Row(RowHeader, Vec<u8>),
    /// A super footer (Go's `RawSuperFooter`).
    Super(SuperFooter, Vec<u8>),
}

impl RawFrame {
    /// A column frame's vector typedefs section.
    pub fn vector_typedefs(&self) -> &[u8] {
        match self {
            RawFrame::Column(h, b) => section(b, COLUMN_HEADER_SIZE as u64, h.vector_typedefs_size),
            _ => &[],
        }
    }

    /// A column frame's locators section.
    pub fn locators(&self) -> &[u8] {
        match self {
            RawFrame::Column(h, b) => section(b, h.locators_offset(), h.locators_size),
            _ => &[],
        }
    }

    /// A frame's typedefs section (of a column frame, the typedefs of its
    /// type values).
    pub fn typedefs(&self) -> &[u8] {
        match self {
            RawFrame::Column(h, b) => section(b, h.typedefs_offset(), h.typedefs_size),
            RawFrame::Row(h, b) => section(b, ROW_HEADER_SIZE as u64, h.typedefs_size),
            RawFrame::Super(..) => &[],
        }
    }

    /// A super footer's fused type, a type value.
    pub fn fused_type_bytes(&self) -> &[u8] {
        match self {
            RawFrame::Super(f, b) => section(b, SUPER_FOOTER_SIZE as u64, f.fused_type_size),
            _ => &[],
        }
    }

    /// A super footer's zone maps section, a column frame.
    pub fn zone_map_bytes(&self) -> &[u8] {
        match self {
            RawFrame::Super(f, b) => section(
                b,
                SUPER_FOOTER_SIZE as u64 + f.fused_type_size,
                f.zone_map_size,
            ),
            _ => &[],
        }
    }
}

/// The `size` bytes at `off` in `b`, cut short at the end of `b` (as
/// Go's `io.ReadAll` of a section reader is).
fn section(b: &[u8], off: u64, size: u64) -> &[u8] {
    let start = (off.min(b.len() as u64)) as usize;
    let end = (off.saturating_add(size).min(b.len() as u64)) as usize;
    &b[start..end]
}

/// Reads the frames and super footers of a BSUP file in order (Go's
/// `RawReader`).
pub struct RawReader<R> {
    r: R,
}

impl<R: Read> RawReader<R> {
    /// Go's `NewRawReader`.
    pub fn new(r: R) -> RawReader<R> {
        RawReader { r }
    }

    /// Go's `Next`: the next frame or super footer, or `None` at the end.
    pub fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        let Some(buf) = next_frame_buffer(&mut self.r)? else {
            return Ok(None);
        };
        let size = buf.len() as u64;
        Ok(match read_next_header(&buf, 0, size)? {
            None => None,
            Some(Header::Column(h)) => Some(RawFrame::Column(h, buf)),
            Some(Header::Row(h)) => Some(RawFrame::Row(h, buf)),
            Some(Header::Super(f)) => Some(RawFrame::Super(f, buf)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bsup::{Writer, WriterOptions};
    use crate::{Context, Value};

    #[test]
    fn sections() {
        let sctx = Context::new();
        let mut bytes = Vec::new();
        for column_frames in [true, false] {
            let mut w = Writer::with_options(
                Vec::new(),
                WriterOptions {
                    column_frames,
                    ..WriterOptions::default()
                },
            );
            w.write_value(&Value::record([("a", Value::Int64(1))]))
                .unwrap();
            bytes.extend(w.finish().unwrap());
        }
        let mut r = RawReader::new(&bytes[..]);
        let mut kinds = Vec::new();
        while let Some(f) = r.next_frame().unwrap() {
            match &f {
                RawFrame::Column(h, b) => {
                    assert_eq!(h.frame_size, b.len() as u64);
                    assert_eq!(f.vector_typedefs().len() as u64, h.vector_typedefs_size);
                    assert_eq!(f.locators().len() as u64, h.locators_size);
                    kinds.push("column");
                }
                RawFrame::Row(h, b) => {
                    assert_eq!(h.frame_size, b.len() as u64);
                    assert_eq!(f.typedefs().len() as u64, h.typedefs_size);
                    kinds.push("row");
                }
                RawFrame::Super(s, b) => {
                    assert_eq!(s.footer_size, b.len() as u64);
                    let t = sctx.lookup_by_value(f.fused_type_bytes()).unwrap();
                    assert_eq!(t.to_string(), "{a:int64}");
                    assert_eq!(f.zone_map_bytes().len() as u64, s.zone_map_size);
                    kinds.push("super");
                }
            }
        }
        assert_eq!(kinds, ["column", "super", "row", "super"]);
    }
}
