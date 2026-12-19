//! Reading gzipped input as it's decompressed (Go's `sio/anyio/gzip.go`
//! and `compress/gzip`).

use std::io::{self, BufReader, Read};

use flate2::Crc;
use flate2::bufread::DeflateDecoder;

use super::input::{Input, Track, read_up_to};
use crate::Error;

const GZIP_ID: [u8; 2] = [0x1f, 0x8b];

/// Go's `GzipReader`: the input decompressed if it starts with a gzip
/// header Go's `gzip.NewReader` accepts, else the input as is.
pub fn gunzip(input: Input) -> Result<Input, Error> {
    let mut track = Track::new(input);
    let gzipped = {
        let mut r = track.attempt()?;
        // Go takes a read error here to mean the input isn't gzipped and
        // leaves the error to the reader, which may report a missing
        // format first.
        matches!(read_up_to(&mut r, 2), Ok(id) if id == GZIP_ID) && read_header(&mut r).is_ok()
    };
    let input = track.into_input()?;
    if !gzipped {
        return Ok(input);
    }
    let mut r = BufReader::new(input.into_read());
    read_up_to(&mut r, 2)?;
    read_header(&mut r).map_err(Error::new)?;
    Ok(Input::from_reader(GzipReader {
        state: State::Member(DeflateDecoder::new(r), Crc::new()),
    }))
}

/// A reader of a gzip stream as Go's HTTP transport decodes a response
/// with `Content-Encoding: gzip`: its header is read on the first read,
/// so an empty stream is empty, and its errors are Go's.  Its members are
/// read as [`gunzip`]'s are.
pub fn gzip_decoder(r: impl Read + Send + 'static) -> impl Read + Send {
    GzipReader {
        state: State::Start(BufReader::new(Box::new(r))),
    }
}

/// A reader of the members of a gzip stream, which, unlike Go's, ends
/// after a member followed by bytes that don't begin another (as
/// gzip(1) does).
struct GzipReader {
    state: State,
}

type Source = BufReader<Box<dyn Read + Send>>;

enum State {
    /// Before the first header, which may be missing (Go's
    /// `gzip.NewReader`, which [`gzip_decoder`] calls on its first read).
    Start(Source),
    /// In a member, whose data so far has the checksum and length.
    Member(DeflateDecoder<Source>, Crc),
    /// Between members.
    Between(Source),
    Done,
    Failed(String),
}

impl Read for GzipReader {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        if b.is_empty() {
            return Ok(0);
        }
        loop {
            match std::mem::replace(&mut self.state, State::Done) {
                State::Member(mut d, mut crc) => match d.read(b) {
                    Ok(0) => {
                        let mut r = d.into_inner();
                        match read_trailer(&mut r, &crc) {
                            Ok(()) => self.state = State::Between(r),
                            Err(e) => return self.fail(e),
                        }
                    }
                    Ok(n) => {
                        crc.update(&b[..n]);
                        self.state = State::Member(d, crc);
                        return Ok(n);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                        self.state = State::Member(d, crc);
                    }
                    // flate2 reports a stream cut short as UnexpectedEof
                    // and any other bad deflate data as InvalidInput.
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                        return self.fail("unexpected EOF".into());
                    }
                    Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                        return self.fail("flate: corrupt input".into());
                    }
                    Err(e) => return self.fail(e.to_string()),
                },
                State::Start(mut r) => {
                    // Go reads the ID, method, flags, time, XFL and OS at
                    // once: none is the end, some an unexpected EOF.
                    let b = match read_up_to(&mut r, 10) {
                        Ok(b) => b,
                        Err(e) => return self.fail(e.to_string()),
                    };
                    match b.len() {
                        0 => return Ok(0),
                        1..10 => return self.fail("unexpected EOF".into()),
                        _ if b[..2] != GZIP_ID => return self.fail(INVALID_HEADER.into()),
                        _ => {}
                    }
                    match read_header(&mut (&b[2..]).chain(&mut r)) {
                        Ok(()) => self.state = State::Member(DeflateDecoder::new(r), Crc::new()),
                        Err(e) => return self.fail(e),
                    }
                }
                State::Between(mut r) => {
                    // Another member begins with the gzip ID; anything else
                    // ends the stream.
                    match read_up_to(&mut r, 2) {
                        Ok(id) if id == GZIP_ID => match read_header(&mut r) {
                            Ok(()) => {
                                self.state = State::Member(DeflateDecoder::new(r), Crc::new())
                            }
                            Err(e) => return self.fail(e),
                        },
                        Ok(_) => return Ok(0),
                        Err(e) => return self.fail(e.to_string()),
                    }
                }
                State::Done => return Ok(0),
                State::Failed(e) => {
                    self.state = State::Failed(e.clone());
                    return Err(io::Error::other(e));
                }
            }
        }
    }
}

impl GzipReader {
    fn fail(&mut self, e: String) -> io::Result<usize> {
        self.state = State::Failed(e.clone());
        Err(io::Error::other(e))
    }
}

/// Go's `ErrHeader` and `ErrChecksum`.
const INVALID_HEADER: &str = "gzip: invalid header";
const INVALID_CHECKSUM: &str = "gzip: invalid checksum";

/// Reads `n` bytes, failing as Go's `noEOF(io.ReadFull(...))` does.
fn read_exact(r: &mut impl Read, n: usize) -> Result<Vec<u8>, String> {
    let b = read_up_to(r, n).map_err(|e| e.to_string())?;
    if b.len() < n {
        return Err("unexpected EOF".into());
    }
    Ok(b)
}

/// Go's `gzip.Reader.readHeader` after the two ID bytes: the method must
/// be deflate, the optional fields complete, the name and comment shorter
/// than 512 bytes, and the header checksum, if any, right.  Go doesn't
/// check the reserved flags.
fn read_header(r: &mut impl Read) -> Result<(), String> {
    let mut crc = Crc::new();
    crc.update(&GZIP_ID);
    let b = read_exact(r, 8)?;
    if b[0] != 8 {
        return Err(INVALID_HEADER.into());
    }
    crc.update(&b);
    let flags = b[1];
    if flags & 0x04 != 0 {
        // FEXTRA
        let n = read_exact(r, 2)?;
        crc.update(&n);
        let extra = read_exact(r, usize::from(u16::from_le_bytes([n[0], n[1]])))?;
        crc.update(&extra);
    }
    for flag in [0x08, 0x10] {
        // FNAME and FCOMMENT, each ending with a zero byte.
        if flags & flag != 0 {
            let mut s = Vec::new();
            loop {
                if s.len() == 512 {
                    return Err(INVALID_HEADER.into());
                }
                let c = read_exact(r, 1)?[0];
                s.push(c);
                if c == 0 {
                    break;
                }
            }
            crc.update(&s);
        }
    }
    if flags & 0x02 != 0 {
        // FHCRC: the low 16 bits of the header's CRC-32.
        let b = read_exact(r, 2)?;
        if u16::from_le_bytes([b[0], b[1]]) != crc.sum() as u16 {
            return Err(INVALID_HEADER.into());
        }
    }
    Ok(())
}

/// Reads a member's trailer, its data's CRC-32 and length.
fn read_trailer(r: &mut impl Read, crc: &Crc) -> Result<(), String> {
    let b = read_exact(r, 8)?;
    let sum = u32::from_le_bytes(b[..4].try_into().unwrap());
    let size = u32::from_le_bytes(b[4..].try_into().unwrap());
    if sum != crc.sum() || size != crc.amount() {
        return Err(INVALID_CHECKSUM.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn gzip(b: &[u8]) -> Vec<u8> {
        let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        w.write_all(b).unwrap();
        w.finish().unwrap()
    }

    fn read(b: Vec<u8>) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        gunzip(Input::from_reader(io::Cursor::new(b)))
            .map_err(|e| e.to_string())?
            .into_read()
            .read_to_end(&mut out)
            .map_err(|e| e.to_string())?;
        Ok(out)
    }

    #[test]
    fn members_and_trailing_bytes() {
        let g = gzip(b"{a:1}\n");
        assert_eq!(read(g.clone()).unwrap(), b"{a:1}\n");
        assert_eq!(
            read([g.clone(), g.clone()].concat()).unwrap(),
            b"{a:1}\n{a:1}\n"
        );
        // Bytes after a member that don't begin another are ignored.
        for tail in [&b"\n"[..], b"garbage", b"\x1f", b"\x1f\x00"] {
            assert_eq!(
                read([g.clone(), tail.to_vec()].concat()).unwrap(),
                b"{a:1}\n"
            );
        }
        // A second member that's cut short or bad is an error.
        assert_eq!(
            read([g.clone(), b"\x1f\x8b".to_vec()].concat()),
            Err("unexpected EOF".into())
        );
        assert_eq!(
            read([g.clone(), b"\x1f\x8b\x07\0\0\0\0\0\0\x03".to_vec()].concat()),
            Err(INVALID_HEADER.into())
        );
    }

    /// Go accepts a stream of only a header and one cut before its
    /// trailer, but these are errors here.
    #[test]
    fn truncated() {
        let g = gzip(b"{a:1}\n");
        assert_eq!(read(g[..10].to_vec()), Err("unexpected EOF".into()));
        assert_eq!(
            read(g[..g.len() - 8].to_vec()),
            Err("unexpected EOF".into())
        );
        assert_eq!(
            read(g[..g.len() - 4].to_vec()),
            Err("unexpected EOF".into())
        );
        let mut bad = g.clone();
        let n = bad.len();
        bad[n - 8] ^= 1;
        assert_eq!(read(bad), Err(INVALID_CHECKSUM.into()));
        let mut bad = g.clone();
        bad[12] ^= 0xff;
        assert!(read(bad).is_err());
    }

    fn decode(b: &[u8]) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut r = gzip_decoder(io::Cursor::new(b.to_vec()));
        r.read_to_end(&mut out).map_err(|e| e.to_string())?;
        Ok(out)
    }

    /// HTTP's decoder: as Go's transport, an empty body is empty and a
    /// body that isn't gzipped is an error.
    #[test]
    fn decoder() {
        let g = gzip(b"{a:1}\n");
        assert_eq!(decode(&g).unwrap(), b"{a:1}\n");
        assert_eq!(
            decode(&[g.clone(), g.clone()].concat()).unwrap(),
            b"{a:1}\n{a:1}\n"
        );
        assert_eq!(decode(b"").unwrap(), b"");
        assert_eq!(decode(b"not gzip at all\n"), Err(INVALID_HEADER.into()));
        assert_eq!(
            decode(b"\x1f\x8b\x07\0\0\0\0\0\0\x03"),
            Err(INVALID_HEADER.into())
        );
        for n in [1, 5, 9, 12, g.len() - 8, g.len() - 1] {
            assert_eq!(decode(&g[..n]), Err("unexpected EOF".into()), "{n} bytes");
        }
        let mut bad = g.clone();
        let n = bad.len();
        bad[n - 8] ^= 1;
        assert_eq!(decode(&bad), Err(INVALID_CHECKSUM.into()));
        // The error is returned again on the next read.
        let mut r = gzip_decoder(io::Cursor::new(b"not gzip at all\n".to_vec()));
        let mut buf = [0u8; 16];
        for _ in 0..2 {
            assert_eq!(r.read(&mut buf).unwrap_err().to_string(), INVALID_HEADER);
        }
    }

    /// An input that doesn't start with a header Go accepts isn't
    /// decompressed.
    #[test]
    fn not_gzip() {
        for b in [
            &b""[..],
            b"\x1f",
            b"\x1f\x8b",
            b"\x1f\x8b\x07\0\0\0\0\0\0\x03",
            b"{a:1}",
        ] {
            assert_eq!(read(b.to_vec()).unwrap(), b);
        }
        // Go ignores the reserved flags.
        let mut g = gzip(b"x");
        g[3] |= 0xe0;
        assert_eq!(read(g).unwrap(), b"x");
    }
}
