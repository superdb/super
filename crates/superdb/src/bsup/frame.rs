//! Frames of a BSUP file read by random access (Go's `bsup/frame.go`,
//! `bsup/seekable.go`, `bsup/stream.go`, `bsup/segment.go`, the reading half
//! of `bsup/locator.go` and `bsup/typedefs.go`, and the headers of
//! `bsup/header.go`).
//!
//! Where [`super::Reader`] decodes each frame into values as it reads it,
//! the frames here are read lazily: a [`ColFrame`] holds the metadata of a
//! column frame (its vector typedefs and locators) and reads the segments
//! of its data section, and the typedefs of its type values, only when a
//! loader asks for them, so a projection reads only the data it needs.
//! (The loader, which builds vectors from a column frame, is in the
//! `superdb-vector` crate.)
//!
//! A [`Seekable`] iterates over the frames of a file it can read at any
//! offset and can read the fused type and zone maps of its super frames
//! backward from the end without reading any frame.  A [`Stream`] reads
//! the frames of an input that can't seek, one frame into memory at a time.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex, OnceLock};

use super::{
    check_version, intcomp, le32, le64, lz4, COLUMN_HEADER_SIZE, COLUMN_MAGIC, CONTROL_MAGIC,
    MAX_FRAME_SIZE, MAX_META_SIZE, MAX_SUPER_FRAME_SIZE, ROW_HEADER_SIZE, ROW_MAGIC,
    SUPER_FOOTER_SIZE, SUPER_FOOTER_TRAILER, SUPER_MAGIC,
};
use crate::context::Context;
use crate::error::{Error, Result};
use crate::fuser::Fuser;
use crate::progress::{bump, Meter};
use crate::typedefs::{
    decode_fixed_id, TypeDefs, TypeDefsMapper, MAX_ENUM_SYMBOLS, MAX_RECORD_FIELDS, MAX_UNION_TYPES,
};
use crate::types::{Type, FIRST_COMPLEX_ID};
use crate::value::Value;
use crate::varint::Cursor;

/// Bytes that can be read at any offset (Go's `io.ReaderAt`), such as a
/// file or bytes in memory.  Readers of the frames of one file share it.
pub trait ReadAt: Send + Sync {
    /// Reads `buf.len()` bytes at `off`, failing with
    /// [`io::ErrorKind::UnexpectedEof`] if there are fewer.
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()>;

    /// Returns the number of bytes.
    fn size(&self) -> io::Result<u64>;
}

impl ReadAt for [u8] {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        let end = off.checked_add(buf.len() as u64);
        match end {
            Some(end) if end <= self.len() as u64 => {
                buf.copy_from_slice(&self[off as usize..end as usize]);
                Ok(())
            }
            _ => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.len() as u64)
    }
}

impl ReadAt for Vec<u8> {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        self.as_slice().read_exact_at(buf, off)
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.len() as u64)
    }
}

impl<T: ReadAt + ?Sized> ReadAt for Arc<T> {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        (**self).read_exact_at(buf, off)
    }

    fn size(&self) -> io::Result<u64> {
        (**self).size()
    }
}

impl ReadAt for File {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_exact_at(self, buf, off)
        }
        #[cfg(windows)]
        {
            let (mut buf, mut off) = (buf, off);
            while !buf.is_empty() {
                match std::os::windows::fs::FileExt::seek_read(self, buf, off) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(n) => {
                        buf = &mut buf[n..];
                        off += n as u64;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
        // Elsewhere (e.g., WebAssembly, whose files, if any, are rarely
        // read this way), seek and read on a handle of the file's own,
        // which leaves this one's position alone.
        #[cfg(not(any(unix, windows)))]
        {
            use std::io::{Read, Seek, SeekFrom};
            let mut f = self.try_clone()?;
            f.seek(SeekFrom::Start(off))?;
            f.read_exact(buf)
        }
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }
}

/// A [`ReadAt`] of a reader that can seek, which seeks and reads under a
/// lock.  Its size is that of the reader from its position when it's
/// created, which is its offset 0.
pub struct SeekReadAt<R> {
    r: Mutex<R>,
    start: u64,
    size: u64,
}

impl<R: Read + Seek + Send> SeekReadAt<R> {
    /// Returns a [`ReadAt`] of `r` from its current position.
    pub fn new(mut r: R) -> io::Result<SeekReadAt<R>> {
        let start = r.stream_position()?;
        let end = r.seek(SeekFrom::End(0))?;
        r.seek(SeekFrom::Start(start))?;
        Ok(SeekReadAt {
            r: Mutex::new(r),
            start,
            size: end.saturating_sub(start),
        })
    }
}

impl<R: Read + Seek + Send> ReadAt for SeekReadAt<R> {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        let mut r = self.r.lock().unwrap_or_else(|e| e.into_inner());
        r.seek(SeekFrom::Start(self.start + off))?;
        r.read_exact(buf)
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.size)
    }
}

/// A [`ReadAt`] as a reader that can seek: for an input whose bytes are
/// read at offsets (an object in remote storage), so that a reader of a
/// seekable format can take the [`ReadAt`] back
/// ([`ReadAtReader::into_parts`]) and read it from several threads
/// without the lock a [`SeekReadAt`] takes.
pub struct ReadAtReader {
    r: Arc<dyn ReadAt>,
    pos: u64,
}

impl ReadAtReader {
    /// Returns a reader of `r` from its start.
    pub fn new(r: Arc<dyn ReadAt>) -> ReadAtReader {
        ReadAtReader { r, pos: 0 }
    }

    /// Returns the [`ReadAt`] and the read position.
    pub fn into_parts(self) -> (Arc<dyn ReadAt>, u64) {
        (self.r, self.pos)
    }

    /// Returns the [`ReadAt`] and the read position, keeping the reader.
    pub fn parts(&self) -> (Arc<dyn ReadAt>, u64) {
        (self.r.clone(), self.pos)
    }
}

impl Read for ReadAtReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.r.size()?.saturating_sub(self.pos);
        let n = (buf.len() as u64).min(left) as usize;
        if n == 0 {
            return Ok(0);
        }
        self.r.read_exact_at(&mut buf[..n], self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for ReadAtReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => self.r.size()?.checked_add_signed(d),
        };
        let Some(pos) = pos else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek to a negative position",
            ));
        };
        self.pos = pos;
        Ok(pos)
    }
}

/// The bytes of a [`ReadAt`] from `off` for `size` bytes (Go's
/// `io.SectionReader`).
#[derive(Clone)]
pub struct Section {
    r: Arc<dyn ReadAt>,
    off: u64,
    size: u64,
}

impl Section {
    /// Returns the section of `r` at `off` of `size` bytes.
    pub fn new(r: Arc<dyn ReadAt>, off: u64, size: u64) -> Section {
        Section { r, off, size }
    }

    /// Returns the size of the section.
    pub fn len(&self) -> u64 {
        self.size
    }

    /// Returns true if the section is empty.
    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Reads `buf.len()` bytes at `off` in the section.
    pub fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        match off.checked_add(buf.len() as u64) {
            Some(end) if end <= self.size => self.r.read_exact_at(buf, self.off + off),
            _ => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }

    /// Reads the `n` bytes at `off` in the section.
    fn read(&self, off: u64, n: u64) -> io::Result<Vec<u8>> {
        let mut b = vec![0; n as usize];
        self.read_exact_at(&mut b, off)?;
        Ok(b)
    }
}

/// The encoding kinds of a vector (Go's `KindPlain`, etc.): a vector of any
/// type may be plain or a constant, a vector of a primitive type may also
/// be a dictionary, and a none vector holds the values of an option whose
/// values are all none.
pub const KIND_PLAIN: u8 = 0;
/// See [`KIND_PLAIN`].
pub const KIND_CONST: u8 = 1;
/// See [`KIND_PLAIN`].
pub const KIND_DICT: u8 = 2;
/// See [`KIND_PLAIN`].
pub const KIND_NONE: u8 = 3;

/// Bounds the nesting of vectors in a locator section (Go's
/// `MaxLocatorDepth`).
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub const MAX_LOCATOR_DEPTH: usize = crate::MAX_DEPTH;
/// In a browser, where values nest at most 1,000 levels, vectors may nest
/// twice that: a column frame of values whose fused type has a union at
/// each level (e.g., records nested 1 to 600 deep) nests a union's vectors
/// at each level too.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub const MAX_LOCATOR_DEPTH: usize = 2 * crate::MAX_DEPTH;

/// The compression formats of a [`Segment`].
pub const COMPRESSION_NONE: u8 = 0;
/// See [`COMPRESSION_NONE`].
pub const COMPRESSION_LZ4: u8 = 1;

/// Bounds the ratio of the uncompressed length to the compressed length of
/// an LZ4 block.
const MAX_LZ4_RATIO: u64 = 256;

/// Go's `errMalformedLocators`.
const MALFORMED_LOCATORS: &str = "malformed BSUP locator section";

fn malformed_locators() -> Error {
    Error::msg(MALFORMED_LOCATORS)
}

fn malformed_locators_msg(msg: impl std::fmt::Display) -> Error {
    Error::msg(format!("{MALFORMED_LOCATORS}: {msg}"))
}

/// Where the bytes of a vector are in the data section of a column frame
/// (Go's `Segment`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Segment {
    /// The offset in the data section.
    pub offset: u64,
    /// The length in the data section.
    pub length: u64,
    /// The length uncompressed.
    pub mem_length: u64,
    /// The compression format ([`COMPRESSION_NONE`] or
    /// [`COMPRESSION_LZ4`]).
    pub format: u8,
}

/// Reads the locator section of a column frame, tracking the offset in the
/// data section of the next segment (Go's `LocatorReader`).  Its methods
/// fail if the section is malformed: the section isn't checked when a
/// column frame is read but as a loader decodes it.
pub struct LocatorReader<'a> {
    bytes: &'a [u8],
    off: u64,
    /// The size of the data section, which every segment must be within.
    limit: u64,
    /// The uncompressed length of the segments read.
    mem_length: u64,
}

impl<'a> LocatorReader<'a> {
    /// Go's `NewLocatorReader`: a reader of the locator section `bytes` of
    /// a frame whose data section is `data_size` bytes.
    pub fn new(bytes: &'a [u8], data_size: u64) -> LocatorReader<'a> {
        LocatorReader {
            bytes,
            off: 0,
            limit: data_size,
            mem_length: 0,
        }
    }

    /// Returns the number of bytes not read yet.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Returns true if every byte has been read.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Reads the kind of a vector.
    pub fn read_kind(&mut self) -> Result<u8> {
        let (&kind, rest) = self.bytes.split_first().ok_or_else(malformed_locators)?;
        self.bytes = rest;
        Ok(kind)
    }

    /// Reads a uvarint.
    pub fn read_uvarint(&mut self) -> Result<u64> {
        let mut c = Cursor::new(self.bytes);
        let v = c.uvarint().map_err(|_| malformed_locators())?;
        self.bytes = c.buf;
        Ok(v)
    }

    /// Reads a count (or a type ID), which must fit in 32 bits.
    pub fn read_count(&mut self) -> Result<u32> {
        u32::try_from(self.read_uvarint()?).map_err(|_| malformed_locators())
    }

    /// Reads a segment, which starts where the previous one ended.
    pub fn segment(&mut self) -> Result<Segment> {
        let mut s = Segment {
            offset: self.off,
            format: self.read_kind()?,
            ..Segment::default()
        };
        s.mem_length = self.read_uvarint()?;
        match s.format {
            COMPRESSION_NONE => s.length = s.mem_length,
            COMPRESSION_LZ4 => {
                s.length = self.read_uvarint()?;
                // Bound the uncompressed length by LZ4's maximum
                // compression ratio so a malformed segment can't cause a
                // huge allocation.
                let bound = MAX_LZ4_RATIO
                    .checked_mul(s.length)
                    .and_then(|n| n.checked_add(MAX_LZ4_RATIO));
                if bound.map_or(true, |b| s.mem_length > b) {
                    return Err(malformed_locators());
                }
            }
            f => {
                return Err(malformed_locators_msg(format!(
                    "unknown compression format {f}"
                )))
            }
        }
        if s.length > self.limit - self.off {
            return Err(malformed_locators_msg(format!(
                "segment at offset {} of length {} is past the end of the data section",
                self.off, s.length
            )));
        }
        self.off += s.length;
        self.mem_length = self.mem_length.saturating_add(s.mem_length);
        Ok(s)
    }

    /// Returns the length that the segments read so far have uncompressed.
    pub fn mem_length(&self) -> u64 {
        self.mem_length
    }

    /// Returns true if the segments read so far fill the data section.
    pub fn at_limit(&self) -> bool {
        self.off == self.limit
    }

    /// Reads a value body, distinguishing `None` (a null value) from an
    /// empty body.
    pub fn value(&mut self) -> Result<Option<&'a [u8]>> {
        let n = self.read_uvarint()?;
        if n == 0 {
            return Ok(None);
        }
        let n = n - 1;
        if n > self.bytes.len() as u64 {
            return Err(malformed_locators());
        }
        let (b, rest) = self.bytes.split_at(n as usize);
        self.bytes = rest;
        Ok(Some(b))
    }

    /// Go's `ReadLocatorRoots`: reads the start of a locator section, the
    /// type IDs of the root vectors and, if there's more than one, the
    /// segment of the dynamic tags.
    pub fn roots(&mut self) -> Result<(Vec<u32>, Option<Segment>)> {
        let n = self.read_count()?;
        if n == 0 || n as usize > self.len() {
            return Err(malformed_locators_msg("bad number of root vectors"));
        }
        let mut ids = Vec::with_capacity(n as usize);
        for _ in 0..n {
            ids.push(self.read_count()?);
        }
        let tags = if n > 1 { Some(self.segment()?) } else { None };
        Ok((ids, tags))
    }
}

/// The codes of typedefs (Go's `super.TypeDefRecord`, etc.).
pub mod typedef {
    pub use crate::typedefs::{
        TYPEDEF_ARRAY as ARRAY, TYPEDEF_DECIMAL as DECIMAL, TYPEDEF_ENUM as ENUM,
        TYPEDEF_ERROR as ERROR, TYPEDEF_MAP as MAP, TYPEDEF_NAMED as NAMED,
        TYPEDEF_OPTION as OPTION, TYPEDEF_RECORD as RECORD, TYPEDEF_REF as REF,
        TYPEDEF_SCOPE as SCOPE, TYPEDEF_SCOPED_NAMED as SCOPED_NAMED, TYPEDEF_SET as SET,
        TYPEDEF_SUPER as SUPER, TYPEDEF_UNION as UNION,
    };
}

/// Decodes a typedef of a frame's vector typedefs table (Go's
/// `TypeDefReader`).  Its methods fail if the typedef is malformed.
pub struct TypeDefReader<'a> {
    id: u32,
    c: Cursor<'a>,
}

impl<'a> TypeDefReader<'a> {
    /// Go's `ReadTypeDef`: the code of the typedef of the complex type `id`
    /// in `defs` (see [`typedef`]) and a reader of the rest of it.
    pub fn new(defs: &'a TypeDefs, id: u32) -> Result<(u8, TypeDefReader<'a>)> {
        match defs.serialization(id) {
            Some(b) if !b.is_empty() => Ok((
                b[0],
                TypeDefReader {
                    id,
                    c: Cursor::new(&b[1..]),
                },
            )),
            _ => Err(malformed_locators_msg(format!("bad type ID {id}"))),
        }
    }

    fn bad(&self) -> Error {
        malformed_locators_msg(format!("bad typedef for type ID {}", self.id))
    }

    /// Reads the number of fields of a record, symbols of an enum or
    /// members of a union.
    pub fn length(&mut self, max: usize) -> Result<usize> {
        match self.c.len() {
            Ok(n) if n <= max => Ok(n),
            _ => Err(self.bad()),
        }
    }

    /// Reads the number of fields of a record.
    pub fn record_length(&mut self) -> Result<usize> {
        self.length(MAX_RECORD_FIELDS)
    }

    /// Reads the number of members of a union.
    pub fn union_length(&mut self) -> Result<usize> {
        self.length(MAX_UNION_TYPES)
    }

    /// Reads the number of symbols of an enum.
    pub fn enum_length(&mut self) -> Result<usize> {
        self.length(MAX_ENUM_SYMBOLS)
    }

    /// Reads the name of a field, symbol or named type.
    pub fn name(&mut self) -> Result<String> {
        self.c.name().map_err(|_| self.bad())
    }

    /// Reads the ID of a child type, which must precede the type (only a
    /// named type may refer to a type that doesn't precede it).
    pub fn child(&mut self) -> Result<u32> {
        match self.c.uvarint_u32() {
            Ok(id) if id < self.id => Ok(id),
            _ => Err(self.bad()),
        }
    }

    /// Reads the table ID of a ref type.
    pub fn table(&mut self) -> Result<[u8; 16]> {
        let b = self.c.bytes(16).map_err(|_| self.bad())?;
        let mut t = [0; 16];
        t.copy_from_slice(b);
        Ok(t)
    }

    /// Reads the rest of the typedef of a named type, in a scope or not,
    /// and returns the ID of its inner type, which is the end of it.
    pub fn named_inner(&mut self) -> Result<u32> {
        let at = self.c.buf.len().checked_sub(4).ok_or_else(|| self.bad())?;
        let (id, rest) = decode_fixed_id(&self.c.buf[at..]).ok_or_else(|| self.bad())?;
        self.c.buf = rest;
        Ok(id)
    }
}

/// The header of a column frame (Go's `ColumnHeader`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColumnHeader {
    /// The size of the frame, header included.
    pub frame_size: u64,
    /// The ID of the fused type of the frame's values in its typedefs.
    pub fused_type: u32,
    /// The size of the vector typedefs section.
    pub vector_typedefs_size: u64,
    /// The size of the locators section.
    pub locators_size: u64,
    /// The size of the typedefs section (of type values).
    pub typedefs_size: u64,
}

impl ColumnHeader {
    /// Returns the header's bytes (Go's `Serialize`).
    pub fn serialize(&self) -> [u8; COLUMN_HEADER_SIZE] {
        let mut h = [0u8; COLUMN_HEADER_SIZE];
        h[..4].copy_from_slice(super::COLUMN_MAGIC);
        h[4..6].copy_from_slice(&super::version_bytes());
        h[6..14].copy_from_slice(&self.frame_size.to_le_bytes());
        h[14..18].copy_from_slice(&self.fused_type.to_le_bytes());
        h[18..26].copy_from_slice(&self.vector_typedefs_size.to_le_bytes());
        h[26..34].copy_from_slice(&self.locators_size.to_le_bytes());
        h[34..42].copy_from_slice(&self.typedefs_size.to_le_bytes());
        h
    }

    fn parse(h: &[u8; COLUMN_HEADER_SIZE]) -> Result<ColumnHeader> {
        check_version([h[4], h[5]])?;
        let c = ColumnHeader {
            frame_size: le64(&h[6..]),
            fused_type: le32(&h[14..]),
            vector_typedefs_size: le64(&h[18..]),
            locators_size: le64(&h[26..]),
            typedefs_size: le64(&h[34..]),
        };
        check_size("column frame", c.frame_size, MAX_FRAME_SIZE)?;
        check_size(
            "vector typedefs section",
            c.vector_typedefs_size,
            MAX_META_SIZE,
        )?;
        check_size("locators section", c.locators_size, MAX_META_SIZE)?;
        check_size("typedefs section", c.typedefs_size, MAX_META_SIZE)?;
        if c.data_offset() > c.frame_size {
            return Err(Error::malformed("bad column frame size"));
        }
        Ok(c)
    }

    pub(crate) fn locators_offset(&self) -> u64 {
        COLUMN_HEADER_SIZE as u64 + self.vector_typedefs_size
    }

    pub(crate) fn typedefs_offset(&self) -> u64 {
        self.locators_offset() + self.locators_size
    }

    pub(crate) fn data_offset(&self) -> u64 {
        self.typedefs_offset() + self.typedefs_size
    }

    /// Returns the size of the data section.
    pub fn data_size(&self) -> u64 {
        self.frame_size - self.data_offset()
    }
}

/// The header of a row frame or a control frame (Go's `RowHeader`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowHeader {
    /// The size of the frame, header included.
    pub frame_size: u64,
    /// The ID of the fused type of the frame's values in its typedefs.
    pub fused_type: u32,
    /// The size of the typedefs section.
    pub typedefs_size: u64,
    /// True for a control frame.
    pub control: bool,
}

impl RowHeader {
    /// Returns the header's bytes (Go's `Serialize`).
    pub fn serialize(&self) -> [u8; ROW_HEADER_SIZE] {
        let mut h = [0u8; ROW_HEADER_SIZE];
        let magic = if self.control {
            super::CONTROL_MAGIC
        } else {
            super::ROW_MAGIC
        };
        h[..4].copy_from_slice(magic);
        h[4..6].copy_from_slice(&super::version_bytes());
        h[6..14].copy_from_slice(&self.frame_size.to_le_bytes());
        h[14..18].copy_from_slice(&self.fused_type.to_le_bytes());
        h[18..26].copy_from_slice(&self.typedefs_size.to_le_bytes());
        h
    }

    fn parse(h: &[u8; ROW_HEADER_SIZE], control: bool) -> Result<RowHeader> {
        check_version([h[4], h[5]])?;
        let r = RowHeader {
            frame_size: le64(&h[6..]),
            fused_type: le32(&h[14..]),
            typedefs_size: le64(&h[18..]),
            control,
        };
        check_size("row frame", r.frame_size, MAX_FRAME_SIZE)?;
        check_size("typedefs section", r.typedefs_size, MAX_META_SIZE)?;
        if ROW_HEADER_SIZE as u64 + r.typedefs_size > r.frame_size {
            return Err(Error::malformed("bad row frame size"));
        }
        Ok(r)
    }
}

/// The footer of a super frame (Go's `SuperFooter`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SuperFooter {
    /// The size of the footer, trailer included.
    pub footer_size: u64,
    /// The size of the fused type value.
    pub fused_type_size: u64,
    /// The size of the zone maps section.
    pub zone_map_size: u64,
    /// The size of the frames of the super frame.
    pub super_frame_size: u64,
}

impl SuperFooter {
    /// Returns the footer's fixed part (Go's `Serialize`), which is
    /// followed by the fused type, the zone maps and the trailer.
    pub fn serialize(&self) -> [u8; SUPER_FOOTER_SIZE] {
        let mut h = [0u8; SUPER_FOOTER_SIZE];
        h[..4].copy_from_slice(super::SUPER_MAGIC);
        h[4..6].copy_from_slice(&super::version_bytes());
        h[6..14].copy_from_slice(&self.footer_size.to_le_bytes());
        h[14..22].copy_from_slice(&self.fused_type_size.to_le_bytes());
        h[22..30].copy_from_slice(&self.zone_map_size.to_le_bytes());
        h[30..38].copy_from_slice(&self.super_frame_size.to_le_bytes());
        h
    }

    fn parse(h: &[u8; SUPER_FOOTER_SIZE]) -> Result<SuperFooter> {
        check_version([h[4], h[5]])?;
        let s = SuperFooter {
            footer_size: le64(&h[6..]),
            fused_type_size: le64(&h[14..]),
            zone_map_size: le64(&h[22..]),
            super_frame_size: le64(&h[30..]),
        };
        // Go's SuperFooter.check, in its order.
        check_size("super footer", s.footer_size, MAX_META_SIZE)?;
        check_size("footer fused types", s.fused_type_size, MAX_META_SIZE)?;
        check_size("footer zone maps", s.zone_map_size, MAX_META_SIZE)?;
        check_size("super frame", s.super_frame_size, MAX_SUPER_FRAME_SIZE)?;
        let min = SUPER_FOOTER_SIZE as u64
            + SUPER_FOOTER_TRAILER as u64
            + s.fused_type_size
            + s.zone_map_size;
        if s.footer_size < min {
            return Err(Error::malformed("bad super footer size"));
        }
        Ok(s)
    }
}

/// A frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Header {
    /// A column frame.
    Column(ColumnHeader),
    /// A row frame or a control frame.
    Row(RowHeader),
    /// A super footer.
    Super(SuperFooter),
}

impl Header {
    /// Returns the size of the frame or footer, header included.
    pub fn size(&self) -> u64 {
        match self {
            Header::Column(h) => h.frame_size,
            Header::Row(h) => h.frame_size,
            Header::Super(h) => h.footer_size,
        }
    }
}

/// Go's `readNextHeader`: the header at `off` in `r`, or `None` at the end
/// of `r`.
pub(crate) fn read_next_header(r: &dyn ReadAt, off: u64, size: u64) -> Result<Option<Header>> {
    if off >= size {
        return Ok(None);
    }
    let mut magic = [0u8; 4];
    read_header_bytes(r, off, &mut magic)?;
    Ok(Some(match &magic {
        m if m == SUPER_MAGIC => {
            let mut h = [0u8; SUPER_FOOTER_SIZE];
            read_header_bytes(r, off, &mut h)?;
            Header::Super(SuperFooter::parse(&h)?)
        }
        m if m == COLUMN_MAGIC => {
            let mut h = [0u8; COLUMN_HEADER_SIZE];
            read_header_bytes(r, off, &mut h)?;
            Header::Column(ColumnHeader::parse(&h)?)
        }
        m if m == ROW_MAGIC || m == CONTROL_MAGIC => {
            let mut h = [0u8; ROW_HEADER_SIZE];
            read_header_bytes(r, off, &mut h)?;
            Header::Row(RowHeader::parse(&h, m == CONTROL_MAGIC)?)
        }
        _ => {
            return Err(Error::malformed(format!(
                "unknown frame magic {:?}",
                String::from_utf8_lossy(&magic)
            )))
        }
    }))
}

fn read_header_bytes(r: &dyn ReadAt, off: u64, buf: &mut [u8]) -> Result<()> {
    r.read_exact_at(buf, off).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            Error::malformed("truncated frame header")
        } else {
            e.into()
        }
    })
}

fn check_size(what: &str, size: u64, max: u64) -> Result<()> {
    if size > max {
        return Err(Error::msg(format!(
            "out-of-range value: {what}: found {size}, max {max}"
        )));
    }
    Ok(())
}

fn truncated(e: io::Error) -> Error {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        Error::malformed("truncated frame")
    } else {
        e.into()
    }
}

/// A frame of a BSUP file (Go's `Frame`).
#[derive(Clone)]
pub enum Frame {
    /// A column frame.
    Column(Arc<ColFrame>),
    /// A row frame or a control frame.
    Row(RowFrame),
}

/// A column frame (Go's `ColFrame`): its vector typedefs and locators,
/// read when the frame is, and its typedefs section and data section,
/// read as a loader needs them.
pub struct ColFrame {
    header: ColumnHeader,
    vector_defs: Arc<TypeDefs>,
    locators: Vec<u8>,
    /// The typedefs section (of type values), read on first use.
    typedefs: Section,
    loaded_typedefs: OnceLock<std::result::Result<Arc<TypeDefs>, String>>,
    data: Section,
    /// The meter that counts the bytes read of the data and typedefs
    /// sections, once linked (Go's `progress`).
    progress: Mutex<Option<Arc<Meter>>>,
}

impl ColFrame {
    /// Go's `newColFrame`: reads the vector typedefs and locator sections
    /// of the column frame at `off` in `r` with header `header`, but doesn't
    /// decode the locators.
    fn new(r: &Arc<dyn ReadAt>, off: u64, header: ColumnHeader) -> Result<ColFrame> {
        let start = off + COLUMN_HEADER_SIZE as u64;
        let n = header.vector_typedefs_size + header.locators_size;
        let mut b = vec![0; n as usize];
        r.read_exact_at(&mut b, start).map_err(truncated)?;
        let locators = b.split_off(header.vector_typedefs_size as usize);
        let vector_defs = TypeDefs::from_bytes(&b)
            .ok_or_else(|| Error::msg("malformed BSUP vector typedefs section"))?;
        let typedefs = Section::new(
            r.clone(),
            off + header.typedefs_offset(),
            header.typedefs_size,
        );
        let data = Section::new(r.clone(), off + header.data_offset(), header.data_size());
        Ok(ColFrame {
            header,
            vector_defs: Arc::new(vector_defs),
            locators,
            typedefs,
            loaded_typedefs: OnceLock::new(),
            data,
            progress: Mutex::new(None),
        })
    }

    /// Returns the frame's header.
    pub fn header(&self) -> &ColumnHeader {
        &self.header
    }

    /// Returns the frame's vector typedefs table, the types of its vectors.
    pub fn vector_type_defs(&self) -> &Arc<TypeDefs> {
        &self.vector_defs
    }

    /// Returns the frame's typedefs table of the types of type values
    /// (e.g., the subtypes of super vectors), reading it on first use (Go's
    /// `TypeDefs().LoadSubtypes()`).
    pub fn type_defs(&self) -> Result<Arc<TypeDefs>> {
        self.loaded_typedefs
            .get_or_init(|| {
                let b = self
                    .typedefs
                    .read(0, self.typedefs.len())
                    .map_err(|e| format!("load subtypes failed: {e}"))?;
                if let Some(p) = self.meter() {
                    bump(&p.type_bytes_loaded, b.len() as i64);
                }
                TypeDefs::from_bytes(&b)
                    .map(Arc::new)
                    .ok_or_else(|| "malformed BSUP typedefs section".to_string())
            })
            .clone()
            .map_err(Error::msg)
    }

    /// Returns a reader of the frame's locator section (Go's `Locators`).
    pub fn locators(&self) -> LocatorReader<'_> {
        LocatorReader::new(&self.locators, self.data.len())
    }

    /// Returns the size of the frame.
    pub fn size(&self) -> u64 {
        self.header.frame_size
    }

    /// Go's `LinkProgress`: from now on, the bytes a loader reads of the
    /// frame's data and typedefs sections are added to `p`, in place of
    /// the meter it was linked to before, if any.  (The typedefs section
    /// is read once, by the first load that needs it, and counted in the
    /// meter linked then.)
    pub fn link_progress(&self, p: &Arc<Meter>) {
        *self.progress.lock().unwrap_or_else(|e| e.into_inner()) = Some(p.clone());
    }

    /// The meter the frame is linked to, if any.
    fn meter(&self) -> Option<Arc<Meter>> {
        self.progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the size of the frame's vector typedefs and locators.
    pub fn meta_size(&self) -> u64 {
        self.header.vector_typedefs_size + self.header.locators_size
    }

    /// Returns the size of the frame's typedefs section.
    pub fn type_size(&self) -> u64 {
        self.header.typedefs_size
    }

    /// Go's `Segment.Read`: the bytes of `s`, uncompressed.
    pub fn read_segment(&self, s: &Segment) -> Result<Vec<u8>> {
        if s.length == 0 {
            // Go reads nothing for an empty segment.
            return Ok(vec![0; s.mem_length as usize]);
        }
        let b = self.data.read(s.offset, s.length).map_err(truncated)?;
        if let Some(p) = self.meter() {
            bump(&p.data_bytes_loaded, b.len() as i64);
        }
        match s.format {
            COMPRESSION_NONE => Ok(b),
            COMPRESSION_LZ4 => lz4::decompress(&b, s.mem_length as usize).and_then(|out| {
                if out.len() as u64 != s.mem_length {
                    Err(Error::msg(format!(
                        "bsup: got {} uncompressed bytes, expected {}",
                        out.len(),
                        s.mem_length
                    )))
                } else {
                    Ok(out)
                }
            }),
            f => Err(Error::msg(format!(
                "bsup: unknown compression format 0x{f:x}"
            ))),
        }
    }

    /// Go's `ReadUint32s`: the uint32s compressed in `s`.
    pub fn read_uint32s(&self, s: &Segment) -> Result<Vec<u32>> {
        intcomp::uint32s(&self.read_segment(s)?)
    }

    /// The uint64s compressed in `s`.
    pub fn read_uint64s(&self, s: &Segment) -> Result<Vec<u64>> {
        intcomp::uint64s(&self.read_segment(s)?)
    }

    /// The int64s compressed in `s`.
    pub fn read_int64s(&self, s: &Segment) -> Result<Vec<i64>> {
        intcomp::int64s(&self.read_segment(s)?)
    }

    /// Decodes the values of the frame into `sctx` with the value decoder
    /// (as [`super::Reader`] does), reading the whole frame.
    pub fn values(&self, sctx: &Context) -> Result<Vec<Value>> {
        let type_values = self
            .typedefs
            .read(0, self.typedefs.len())
            .map_err(truncated)?;
        let data = self.data.read(0, self.data.len()).map_err(truncated)?;
        super::column::decode_column_frame(
            sctx,
            self.header.fused_type,
            &self.vector_defs.bytes(),
            &self.locators,
            &type_values,
            &data,
        )
    }
}

/// A row frame or a control frame (Go's `RowFrame`).
#[derive(Clone)]
pub struct RowFrame {
    header: RowHeader,
    frame: Section,
}

impl RowFrame {
    /// Returns the frame's header.
    pub fn header(&self) -> &RowHeader {
        &self.header
    }

    /// Returns true for a control frame.
    pub fn is_control(&self) -> bool {
        self.header.control
    }

    /// Returns the size of the frame.
    pub fn size(&self) -> u64 {
        self.header.frame_size
    }

    /// Returns the size of the frame's typedefs section.
    pub fn type_size(&self) -> u64 {
        self.header.typedefs_size
    }

    /// Go's `DeserializeValues`: the values of the frame, whose types are
    /// created in `sctx`.
    pub fn values(&self, sctx: &Context) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        self.read_values(sctx, |ty, body| -> Result<()> {
            out.push(Value::decode(sctx, ty, body)?);
            Ok(())
        })?;
        Ok(out)
    }

    /// Calls `f` with the type and body of each value of the frame, in
    /// order, whose types are created in `sctx` (the loop of Go's
    /// `RowFrame.Deserialize`, which hands each to a vector builder).  It
    /// stops at the first error from `f`.  The bodies aren't checked: see
    /// [`Value::check`].
    pub fn read_values<E: From<Error>>(
        &self,
        sctx: &Context,
        mut f: impl FnMut(&Type, &[u8]) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        let body = self
            .frame
            .read(
                ROW_HEADER_SIZE as u64,
                self.frame.len() - ROW_HEADER_SIZE as u64,
            )
            .map_err(truncated)?;
        let (typedefs, values) = body.split_at(self.header.typedefs_size as usize);
        let defs =
            TypeDefs::from_bytes(typedefs).ok_or_else(|| Error::malformed("bad typedefs table"))?;
        let mut defs = TypeDefsMapper::new(sctx, Arc::new(defs));
        super::column::lookup(&mut defs, self.header.fused_type)?;
        defs.add_labels();
        let mut c = Cursor::new(values);
        // Runs of values of one type are common, so the last type is kept
        // to skip the mapper's lookup.
        let mut last: Option<(u32, Type)> = None;
        while !c.is_empty() {
            let id = c.uvarint_u32()?;
            let ty = match &last {
                Some((last_id, ty)) if *last_id == id => ty,
                _ => &last.insert((id, super::column::lookup(&mut defs, id)?)).1,
            };
            f(ty, c.body()?)?;
        }
        Ok(())
    }
}

/// An iterator over the frames of a sequence of super frames (Go's
/// `FrameIter`).
pub trait FrameIter: Send {
    /// Returns the next frame, or `None` at the end.
    fn next_frame(&mut self) -> Result<Option<Frame>>;

    /// Returns the fused type of the frames, created in `sctx`, or `None`
    /// if it isn't known without reading every frame (as for a stream).
    fn fused_type(&mut self, sctx: &Context) -> Result<Option<Type>>;

    /// Whether reading a frame may wait indefinitely, as reading a pipe
    /// may, rather than only for storage to answer, as reading a file at
    /// an offset does.  A reader that stops early mustn't wait for such a
    /// read.
    fn may_block(&self) -> bool {
        true
    }
}

/// The frames of a file read by random access (Go's `Seekable`).
pub struct Seekable {
    r: Arc<dyn ReadAt>,
    off: u64,
}

impl Seekable {
    /// Go's `NewSeekable`.
    pub fn new(r: Arc<dyn ReadAt>) -> Seekable {
        Seekable { r, off: 0 }
    }

    fn frame_at(&self, off: u64, h: Header) -> Result<Frame> {
        match h {
            Header::Column(h) => Ok(Frame::Column(Arc::new(ColFrame::new(&self.r, off, h)?))),
            Header::Row(h) => {
                if off + h.frame_size > self.r.size()? {
                    return Err(Error::malformed("truncated frame"));
                }
                Ok(Frame::Row(RowFrame {
                    header: h,
                    frame: Section::new(self.r.clone(), off, h.frame_size),
                }))
            }
            Header::Super(_) => unreachable!(),
        }
    }

    /// Go's `readFooterBackward`: the footer that ends at `off`.
    fn read_footer_backward(&self, off: u64) -> Result<SuperFooter> {
        let mut size = [0u8; 8];
        if off < 8 {
            return Err(Error::msg(format!("short super footer: {off} bytes")));
        }
        read_header_bytes(&*self.r, off - 8, &mut size)?;
        let footer_size = u64::from_le_bytes(size);
        check_size("super footer", footer_size, MAX_META_SIZE)?;
        if footer_size == 0 {
            return Err(Error::msg("super footer illegal size 0"));
        }
        if footer_size > off {
            return Err(Error::msg(format!(
                "super footer size {footer_size} bytes, larger than buffer {off} bytes"
            )));
        }
        let mut h = [0u8; SUPER_FOOTER_SIZE];
        read_header_bytes(&*self.r, off - footer_size, &mut h)?;
        if &h[..4] != SUPER_MAGIC {
            return Err(Error::msg(format!(
                "invalid super footer ending at offset {off} bytes"
            )));
        }
        let footer = SuperFooter::parse(&h)?;
        if footer.footer_size != footer_size {
            return Err(Error::msg(format!(
                "super footer size mismatch: {footer_size} vs {} (ending at offset {off})",
                footer.footer_size
            )));
        }
        Ok(footer)
    }

    /// Go's `FilterFrames`: the offsets of the column frames that `filter`
    /// selects from the zone maps of each super frame, in the order of the
    /// file.  `filter` is called with the zone maps frame of each super
    /// frame and the super frame's fused type (as a type value's bytes,
    /// empty if it has none: see [`super::bounds_cover`] for its use), from
    /// the first super frame to the last, and returns the
    /// offsets, relative to the start of the super frame, of the frames to
    /// read.  If a super frame has no zone maps (e.g., it's of row frames),
    /// it returns `None` and every frame must be read.
    ///
    /// Go calls `filter` from the last super frame to the first, as it
    /// finds them by their footers, and returns their frames in that order,
    /// so a file of several super frames (e.g., files concatenated) is read
    /// backward a super frame at a time (a Go bug; see DIVERGENCES.md).
    pub fn filter_frames(
        &self,
        mut filter: impl FnMut(Arc<ColFrame>, &[u8]) -> Result<Vec<u64>>,
    ) -> Result<Option<Vec<u64>>> {
        // The super frames, last first: their offsets, footers, and the
        // offsets of their zone maps.
        let mut supers = Vec::new();
        let mut off = self.r.size()?;
        while off > 0 {
            let footer = self.read_footer_backward(off)?;
            off -= footer.footer_size;
            let fused_off = off + SUPER_FOOTER_SIZE as u64;
            let zone_map_off = fused_off + footer.fused_type_size;
            off = off
                .checked_sub(footer.super_frame_size)
                .ok_or_else(|| Error::msg("super footer back pointer overflow"))?;
            if footer.zone_map_size == 0 {
                return Ok(None);
            }
            let mut fused = vec![0; footer.fused_type_size as usize];
            read_header_bytes(&*self.r, fused_off, &mut fused)?;
            supers.push((off, footer, fused, zone_map_off));
        }
        let mut offs = Vec::new();
        for (off, footer, fused, zone_map_off) in supers.into_iter().rev() {
            let section = Arc::new(Section::new(
                self.r.clone(),
                zone_map_off,
                footer.zone_map_size,
            ));
            let zone_maps = new_zone_map_frame(section)?;
            for o in filter(Arc::new(zone_maps), &fused)? {
                if o >= footer.super_frame_size {
                    return Err(bad_zone_map_section());
                }
                offs.push(off + o);
            }
        }
        Ok(Some(offs))
    }
}

impl ReadAt for Section {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        Section::read_exact_at(self, buf, off)
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.size)
    }
}

fn bad_zone_map_section() -> Error {
    Error::msg("corrupt super footer zone maps section")
}

/// Go's `NewZoneMapFrame`: the zone maps frame in `r`, which holds the zone
/// maps section of a super footer.
pub fn new_zone_map_frame(r: Arc<dyn ReadAt>) -> Result<ColFrame> {
    let size = r.size()?;
    match read_next_header(&*r, 0, size)? {
        Some(Header::Column(h)) if h.frame_size == size => ColFrame::new(&r, 0, h),
        _ => Err(bad_zone_map_section()),
    }
}

impl FrameIter for Seekable {
    fn may_block(&self) -> bool {
        false
    }

    fn next_frame(&mut self) -> Result<Option<Frame>> {
        let size = self.r.size()?;
        loop {
            let Some(h) = read_next_header(&*self.r, self.off, size)? else {
                return Ok(None);
            };
            let off = self.off;
            self.off += h.size();
            if let Header::Super(f) = h {
                if off + f.footer_size > size {
                    return Err(Error::malformed("truncated super footer"));
                }
                continue;
            }
            return self.frame_at(off, h).map(Some);
        }
    }

    /// Go's `Seekable.FusedType`, which reads the fused types of the super
    /// footers backward from the end of the file.
    fn fused_type(&mut self, sctx: &Context) -> Result<Option<Type>> {
        let mut off = self.r.size()?;
        let mut fuser = Fuser::new(sctx);
        while off > 0 {
            let footer = self.read_footer_backward(off)?;
            off -= footer.footer_size;
            if footer.fused_type_size != 0 {
                let mut b = vec![0; footer.fused_type_size as usize];
                read_header_bytes(&*self.r, off + SUPER_FOOTER_SIZE as u64, &mut b)?;
                let typ = sctx
                    .lookup_fused_type(&b)
                    .map_err(|e| Error::msg(format!("super footer fused type: {e}")))?;
                fuser.fuse(&typ)?;
            }
            off = off
                .checked_sub(footer.super_frame_size)
                .ok_or_else(|| Error::msg("super footer back pointer overflow"))?;
        }
        Ok(fuser.fused_type())
    }
}

/// The column frames of a [`Seekable`] at given offsets (Go's
/// `OffsetsSeekable`), e.g., those returned by
/// [`Seekable::filter_frames`].
pub struct OffsetsSeekable {
    seekable: Seekable,
    offs: std::vec::IntoIter<u64>,
}

impl OffsetsSeekable {
    /// Go's `NewOffsetsSeekable`.
    pub fn new(seekable: Seekable, offs: Vec<u64>) -> OffsetsSeekable {
        OffsetsSeekable {
            seekable,
            offs: offs.into_iter(),
        }
    }
}

impl FrameIter for OffsetsSeekable {
    fn may_block(&self) -> bool {
        false
    }

    fn next_frame(&mut self) -> Result<Option<Frame>> {
        let Some(off) = self.offs.next() else {
            return Ok(None);
        };
        let size = self.seekable.r.size()?;
        match read_next_header(&*self.seekable.r, off, size)? {
            Some(h @ Header::Column(_)) => self.seekable.frame_at(off, h).map(Some),
            _ => Err(bad_zone_map_section()),
        }
    }

    fn fused_type(&mut self, sctx: &Context) -> Result<Option<Type>> {
        self.seekable.fused_type(sctx)
    }
}

/// The frames of an input that can't seek (Go's `Stream`), each read into
/// memory as it's reached.
pub struct Stream<R> {
    r: R,
}

impl<R: Read + Send> Stream<R> {
    /// Go's `NewStream`.
    pub fn new(r: R) -> Stream<R> {
        Stream { r }
    }
}

impl<R: Read + Send> FrameIter for Stream<R> {
    fn next_frame(&mut self) -> Result<Option<Frame>> {
        loop {
            let Some(buf) = next_frame_buffer(&mut self.r)? else {
                return Ok(None);
            };
            let buf: Arc<dyn ReadAt> = Arc::new(buf);
            let mut s = Seekable::new(buf);
            match s.next_frame()? {
                Some(f) => return Ok(Some(f)),
                // A super footer.
                None => continue,
            }
        }
    }

    fn fused_type(&mut self, _: &Context) -> Result<Option<Type>> {
        Ok(None)
    }
}

/// Go's `scanNextFrameBuffer`: the bytes of the next frame or super footer
/// of `r`, or `None` at its end.
pub(crate) fn next_frame_buffer(r: &mut impl Read) -> Result<Option<Vec<u8>>> {
    // Every frame begins with its magic (4), version (2) and size (8).
    let mut peek = [0u8; 14];
    let n = read_full(r, &mut peek)?;
    if n == 0 {
        return Ok(None);
    }
    // A stream that ends inside a frame is Go's io.ReadFull error.
    if n < peek.len() {
        return Err(Error::msg("unexpected EOF"));
    }
    let size = le64(&peek[6..]);
    if size > MAX_FRAME_SIZE {
        return Err(Error::msg(format!(
            "streaming read of BSUP encountered implausible header size ({size} bytes)"
        )));
    }
    if size < peek.len() as u64 {
        return Err(Error::malformed("bad frame size"));
    }
    let mut buf = vec![0u8; size as usize];
    buf[..14].copy_from_slice(&peek);
    if read_full(r, &mut buf[14..])? < buf.len() - 14 {
        return Err(Error::msg("unexpected EOF"));
    }
    Ok(Some(buf))
}

/// Reads until `buf` is full or the end of `r`, returning the number of
/// bytes read.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(n)
}

/// Returns true if `id` is the ID of a complex type.
pub fn is_complex_id(id: u32) -> bool {
    id >= FIRST_COMPLEX_ID
}
