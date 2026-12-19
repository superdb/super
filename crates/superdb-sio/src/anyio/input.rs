//! Inputs as streams, and reading the start of one again for each
//! format detection tries (Go's `sio/anyio/{track,recorder,bom}.go`).

use std::io::{self, BufRead, BufReader, Cursor, Read, Seek, SeekFrom};

/// A reader that can also seek, such as a file or bytes in memory.  It's
/// also an [`Any`](std::any::Any), so a reader that knows the type of an
/// input it made (e.g., a file) can read it in a way of its own (e.g., at
/// offsets, as the runtime's BSUP reader does).
pub trait ReadSeek: Read + Seek + Send + std::any::Any {}

impl<T: Read + Seek + Send + std::any::Any> ReadSeek for T {}

/// The bytes of an [`Input`]: a reader that can seek, or a stream.
pub enum Source {
    /// A reader that can seek, from its current position.
    Seek(Box<dyn ReadSeek>),
    /// A stream.
    Stream(Box<dyn Read + Send>),
}

/// An input to read: a stream of bytes, which may be seekable.
///
/// Format detection reads the start of an input once for each format it
/// tries.  A seekable input is read again by seeking back, as Go does for
/// an `io.ReadSeeker`; any other is replayed from a record of the bytes
/// read so far, which may grow to 16 MiB (see [`Track`]).
pub struct Input(Src);

enum Src {
    Seek(Box<dyn ReadSeek>),
    Stream(Box<dyn Read + Send>),
}

impl Input {
    /// An input of bytes in memory, which is seekable (as Go's
    /// `storage.NewBytesReader` is).
    pub fn from_bytes<B: AsRef<[u8]> + Send + 'static>(b: B) -> Input {
        Input(Src::Seek(Box::new(Cursor::new(b))))
    }

    /// An input that can seek, such as a file.  It's read from its current
    /// position.
    pub fn from_seekable(r: impl Read + Seek + Send + 'static) -> Input {
        Input(Src::Seek(Box::new(r)))
    }

    /// An input that can't seek, such as a pipe or a decompressor.
    pub fn from_reader(r: impl Read + Send + 'static) -> Input {
        Input(Src::Stream(Box::new(r)))
    }

    /// The input as a seekable reader, if it is one, or a stream.
    pub fn into_source(self) -> Source {
        match self.0 {
            Src::Seek(r) => Source::Seek(r),
            Src::Stream(r) => Source::Stream(r),
        }
    }

    /// The input as a buffered reader, for a format's reader.
    pub(crate) fn into_buf_read(self) -> BufReader<Box<dyn Read + Send>> {
        BufReader::new(self.into_read())
    }

    pub(crate) fn into_read(self) -> Box<dyn Read + Send> {
        match self.0 {
            Src::Seek(r) => Box::new(r),
            Src::Stream(r) => r,
        }
    }

    /// The input without a leading UTF-8 byte order mark (Go's
    /// `SkipBOM`).  A seekable input stays seekable.
    pub(crate) fn skip_bom(self) -> io::Result<Input> {
        match self.0 {
            Src::Seek(mut r) => {
                let pos = r.stream_position()?;
                if read_bom(&mut r)? != UTF8_BOM {
                    r.seek(SeekFrom::Start(pos))?;
                }
                Ok(Input(Src::Seek(r)))
            }
            Src::Stream(mut r) => {
                let b = read_bom(&mut r)?;
                Ok(if b == UTF8_BOM {
                    Input(Src::Stream(r))
                } else {
                    Input(Src::Stream(Box::new(Cursor::new(b).chain(r))))
                })
            }
        }
    }
}

pub(crate) const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";

/// Go's `readBOM`: reads until it has read a UTF-8 byte order mark or a
/// byte that isn't part of one, and returns the bytes read.
pub(crate) fn read_bom(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut b = Vec::new();
    for &want in UTF8_BOM {
        let mut c = [0u8];
        if r.read(&mut c)? == 0 {
            break;
        }
        b.push(c[0]);
        if c[0] != want {
            break;
        }
    }
    Ok(b)
}

/// The first and the largest size of a [`Track`]'s record.  Go's
/// `Recorder` has a `MaxBufferSize` of 10 MiB, but, as it grows its
/// buffer with `slices.Grow`, holds up to about 10.4 MB; a record of
/// 16 MiB holds whatever Go's does (port/DIVERGENCES.md).
const INIT_BUFFER_SIZE: usize = 8 * 1024;
const MAX_BUFFER_SIZE: usize = 16 * 1024 * 1024;

/// Go's `ErrBufferOverflow`.
const BUFFER_OVERFLOW: &str = "buffer exceeded max size trying to infer input format";

/// Go's `Track`: an input read from its start by each [`Track::attempt`]
/// and then, by [`Track::into_input`], by the reader chosen.
pub(crate) struct Track(TrackSrc);

enum TrackSrc {
    /// A seekable input and where it started.
    Seek { r: Box<dyn ReadSeek>, start: u64 },
    /// Go's `Recorder`: the bytes read so far from `r`, and the capacity
    /// the record has grown to, as Go's slice capacity would.
    Record {
        r: Box<dyn Read + Send>,
        buf: Vec<u8>,
        cap: usize,
        eof: bool,
    },
}

impl Track {
    pub(crate) fn new(input: Input) -> Track {
        match input.0 {
            Src::Seek(mut r) => match r.stream_position() {
                Ok(start) => Track(TrackSrc::Seek { r, start }),
                // Go records an input it can't seek.
                Err(_) => Track::record(Box::new(r)),
            },
            Src::Stream(r) => Track::record(r),
        }
    }

    fn record(r: Box<dyn Read + Send>) -> Track {
        Track(TrackSrc::Record {
            r: Box::new(Sticky { r, err: None }),
            buf: Vec::new(),
            cap: INIT_BUFFER_SIZE,
            eof: false,
        })
    }

    /// A reader from the start of the input (Go's `Reset`, then reading
    /// the track).
    pub(crate) fn attempt(&mut self) -> io::Result<Attempt<'_>> {
        if let TrackSrc::Seek { r, start } = &mut self.0 {
            r.seek(SeekFrom::Start(*start))?;
        }
        Ok(Attempt {
            track: &mut self.0,
            off: 0,
        })
    }

    /// The input from its start (Go's `Track.Reader`).
    pub(crate) fn into_input(self) -> io::Result<Input> {
        Ok(match self.0 {
            TrackSrc::Seek { mut r, start } => {
                r.seek(SeekFrom::Start(start))?;
                Input(Src::Seek(r))
            }
            TrackSrc::Record { r, buf, .. } => {
                Input(Src::Stream(Box::new(Cursor::new(buf).chain(r))))
            }
        })
    }
}

/// A reader that, once it has failed, fails again on every read, as Go's
/// readers do.  Without it, a stream whose reader returns an error and
/// then `Ok(0)` (as flate2's decoders and ureq's bodies do) would read as
/// ending cleanly when replayed after format detection.
struct Sticky {
    r: Box<dyn Read + Send>,
    err: Option<(io::ErrorKind, String)>,
}

impl Read for Sticky {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        if let Some((kind, msg)) = &self.err {
            return Err(io::Error::new(*kind, msg.clone()));
        }
        match self.r.read(b) {
            Err(e) if e.kind() != io::ErrorKind::Interrupted => {
                self.err = Some((e.kind(), e.to_string()));
                Err(e)
            }
            res => res,
        }
    }
}

/// A reader of a [`Track`] from its start.
pub(crate) struct Attempt<'a> {
    track: &'a mut TrackSrc,
    off: usize,
}

impl Read for Attempt<'_> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        match &mut *self.track {
            TrackSrc::Seek { r, .. } => r.read(b),
            TrackSrc::Record { r, buf, cap, eof } => loop {
                if self.off < buf.len() {
                    let n = (buf.len() - self.off).min(b.len());
                    b[..n].copy_from_slice(&buf[self.off..self.off + n]);
                    self.off += n;
                    return Ok(n);
                }
                if *eof || b.is_empty() {
                    return Ok(0);
                }
                // As Go's Recorder.fill: read once into the free
                // capacity, doubling it first if there's none, up to the
                // largest size.
                let len = buf.len();
                if len == *cap {
                    if *cap >= MAX_BUFFER_SIZE {
                        return Err(io::Error::other(BUFFER_OVERFLOW));
                    }
                    *cap = (2 * *cap).min(MAX_BUFFER_SIZE);
                }
                buf.resize(*cap, 0);
                let n = loop {
                    match r.read(&mut buf[len..]) {
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        res => break res,
                    }
                };
                match n {
                    Ok(n) => {
                        buf.truncate(len + n);
                        *eof = n == 0;
                    }
                    Err(e) => {
                        buf.truncate(len);
                        return Err(e);
                    }
                }
            },
        }
    }
}

/// Go's `io.ReadFull` of up to `n` bytes: the bytes, or Go's error if
/// there are fewer.
pub(crate) fn read_full(r: &mut impl Read, n: usize) -> Result<Vec<u8>, String> {
    let mut b = Vec::with_capacity(n);
    r.take(n as u64)
        .read_to_end(&mut b)
        .map_err(|e| e.to_string())?;
    match b.len() {
        0 if n > 0 => Err("EOF".into()),
        len if len < n => Err("unexpected EOF".into()),
        _ => Ok(b),
    }
}

/// Reads up to `n` bytes, fewer only at the end of the input.
pub(crate) fn read_up_to(r: &mut impl Read, n: usize) -> io::Result<Vec<u8>> {
    let mut b = Vec::with_capacity(n);
    r.take(n as u64).read_to_end(&mut b)?;
    Ok(b)
}

/// The longest first line [`read_line`] reads: as much as a stream's
/// record holds, so a seekable input is held to the same bound.
pub(crate) const MAX_LINE_SIZE: usize = MAX_BUFFER_SIZE;

/// Reads through the first newline, or to the end of the input.  A line
/// longer than [`MAX_LINE_SIZE`] fails with Go's `bufio: buffer full`
/// (Go's 4 KiB `ReadSlice` buffer is smaller; see port/DIVERGENCES.md),
/// so an endless input without a newline, such as /dev/zero, fails
/// rather than being read forever.
pub(crate) fn read_line(r: impl Read) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    BufReader::new(r.take(MAX_LINE_SIZE as u64)).read_until(b'\n', &mut line)?;
    if line.len() == MAX_LINE_SIZE && line.last() != Some(&b'\n') {
        return Err(io::Error::other("bufio: buffer full"));
    }
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stream of `n` bytes that can't seek.
    fn stream(n: usize) -> Input {
        Input::from_reader(io::repeat(b'x').take(n as u64))
    }

    /// A seekable input that never ends, as /dev/zero.
    struct Zeros;

    impl Read for Zeros {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            b.fill(0);
            Ok(b.len())
        }
    }

    impl Seek for Zeros {
        fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
            Ok(0)
        }
    }

    /// The first line of an input without a newline fails once it's
    /// longer than MAX_LINE_SIZE, whether the input seeks or not and
    /// whether it ends or not (as /dev/zero doesn't).
    #[test]
    fn read_line_of_endless_input_fails() {
        // Bounded inputs first, so that without the limit this fails
        // rather than hangs: a line of MAX_LINE_SIZE + 1 bytes, seekable
        // and not.
        let n = MAX_LINE_SIZE + 1;
        for input in [
            Input::from_bytes(vec![0u8; n]),
            Input::from_reader(io::repeat(0).take(n as u64)),
            Input::from_seekable(Zeros),
            Input::from_reader(Zeros),
        ] {
            let mut t = Track::new(input);
            // Not unwrap_err, which would print a line it read.
            let Err(err) = read_line(t.attempt().unwrap()) else {
                panic!("read a line longer than MAX_LINE_SIZE");
            };
            assert_eq!(err.to_string(), "bufio: buffer full");
        }
        // A line of exactly MAX_LINE_SIZE bytes, newline included, reads.
        let mut b = vec![b'x'; MAX_LINE_SIZE];
        b[MAX_LINE_SIZE - 1] = b'\n';
        b.extend_from_slice(b"more");
        let mut t = Track::new(Input::from_bytes(b));
        assert_eq!(
            read_line(t.attempt().unwrap()).unwrap().len(),
            MAX_LINE_SIZE
        );
    }

    #[test]
    fn attempts_replay_the_start() {
        for input in [
            Input::from_bytes(b"abcdef".to_vec()),
            Input::from_reader(&b"abcdef"[..]),
        ] {
            let mut t = Track::new(input);
            assert_eq!(read_up_to(&mut t.attempt().unwrap(), 2).unwrap(), b"ab");
            assert_eq!(read_up_to(&mut t.attempt().unwrap(), 4).unwrap(), b"abcd");
            let mut rest = Vec::new();
            t.into_input()
                .unwrap()
                .into_read()
                .read_to_end(&mut rest)
                .unwrap();
            assert_eq!(rest, b"abcdef");
        }
    }

    /// A stream's record may grow to 16 MiB but no further.  (Go's holds
    /// up to about 10.4 MB, so an 8 MiB value is detected in both.)
    #[test]
    fn record_is_bounded() {
        let mut t = Track::new(stream(20 << 20));
        assert_eq!(
            read_up_to(&mut t.attempt().unwrap(), 16 << 20)
                .unwrap()
                .len(),
            16 << 20
        );
        let Err(err) = read_up_to(&mut t.attempt().unwrap(), (16 << 20) + 1) else {
            panic!("read more than 16 MiB of a stream");
        };
        assert_eq!(err.to_string(), BUFFER_OVERFLOW);
        // A seekable input isn't bounded.
        let mut t = Track::new(Input::from_bytes(vec![b'x'; 20 << 20]));
        assert_eq!(
            read_up_to(&mut t.attempt().unwrap(), 20 << 20)
                .unwrap()
                .len(),
            20 << 20
        );
    }

    /// A stream's error is returned again on every read, in each attempt
    /// and after, though its reader returns `Ok(0)` after the error.
    #[test]
    fn stream_errors_are_sticky() {
        struct FailOnce(bool);
        impl Read for FailOnce {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                if std::mem::replace(&mut self.0, true) {
                    Ok(0)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected EOF",
                    ))
                }
            }
        }
        let mut t = Track::new(Input::from_reader(
            io::Cursor::new(b"ab").chain(FailOnce(false)),
        ));
        assert_eq!(
            read_up_to(&mut t.attempt().unwrap(), 4)
                .unwrap_err()
                .to_string(),
            "unexpected EOF"
        );
        assert_eq!(read_up_to(&mut t.attempt().unwrap(), 2).unwrap(), b"ab");
        assert_eq!(
            read_up_to(&mut t.attempt().unwrap(), 3)
                .unwrap_err()
                .to_string(),
            "unexpected EOF"
        );
        let mut rest = Vec::new();
        let err = t
            .into_input()
            .unwrap()
            .into_read()
            .read_to_end(&mut rest)
            .unwrap_err();
        assert_eq!(
            (rest.as_slice(), err.to_string().as_str()),
            (&b"ab"[..], "unexpected EOF")
        );
    }

    #[test]
    fn skips_bom() {
        for (input, want) in [
            (&b"\xef\xbb\xbfab"[..], &b"ab"[..]),
            (b"\xef\xbbab", b"\xef\xbbab"),
            (b"ab", b"ab"),
            (b"", b""),
        ] {
            for input in [Input::from_reader(input), Input::from_bytes(input)] {
                let mut out = Vec::new();
                input
                    .skip_bom()
                    .unwrap()
                    .into_read()
                    .read_to_end(&mut out)
                    .unwrap();
                assert_eq!(out, want);
            }
        }
    }
}
