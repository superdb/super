//! The parts of the zstd crate's API that parquet and arrow-ipc use,
//! decoding with ruzstd (see Cargo.toml).

use std::io;

fn decode(mut src: &[u8]) -> io::Result<Vec<u8>> {
    use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
    use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
    let err =
        |e: FrameDecoderError| io::Error::new(io::ErrorKind::InvalidData, format!("zstd: {e}"));
    let mut out = Vec::new();
    let mut decoder = FrameDecoder::new();
    let mut chunk = vec![0u8; 64 << 10];
    while !src.is_empty() {
        match decoder.init(&mut src) {
            Ok(()) => {}
            Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                length,
                ..
            })) => {
                src = src.get(length as usize..).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "zstd: truncated skippable frame",
                    )
                })?;
                continue;
            }
            Err(e) => return Err(err(e)),
        }
        // A header's size is a hint (it can be wrong): at most 256 MiB.
        out.reserve(decoder.content_size().min(256 << 20) as usize);
        loop {
            decoder
                .decode_blocks(&mut src, BlockDecodingStrategy::UptoBytes(1 << 20))
                .map_err(err)?;
            loop {
                let n = io::Read::read(&mut decoder, &mut chunk)?;
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&chunk[..n]);
            }
            if decoder.is_finished() {
                break;
            }
        }
    }
    Ok(out)
}

fn no_compression() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "zstd compression is not in the WebAssembly build",
    )
}

pub mod zstd_safe {
    //! zstd_safe's frame header and bound functions.

    /// The error of [`get_frame_content_size`] (zstd_safe's).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ContentSizeError;

    impl std::fmt::Display for ContentSizeError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("invalid zstd frame header")
        }
    }

    impl std::error::Error for ContentSizeError {}

    /// The content size a zstd frame's header gives, or `None` if it
    /// doesn't give one.
    pub fn get_frame_content_size(src: &[u8]) -> Result<Option<u64>, ContentSizeError> {
        const MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
        if src.len() < 5 || src[..4] != MAGIC {
            return Err(ContentSizeError);
        }
        let fhd = src[4];
        let single_segment = fhd & 0x20 != 0;
        let dict_id_size = [0, 1, 2, 4][(fhd & 3) as usize];
        let fcs_size = match fhd >> 6 {
            0 if single_segment => 1,
            0 => return Ok(None),
            1 => 2,
            2 => 4,
            _ => 8,
        };
        let start = 5 + usize::from(!single_segment) + dict_id_size;
        let field = src.get(start..start + fcs_size).ok_or(ContentSizeError)?;
        let mut v = 0u64;
        for (k, &b) in field.iter().enumerate() {
            v |= u64::from(b) << (8 * k);
        }
        Ok(Some(if fcs_size == 2 { v + 256 } else { v }))
    }

    /// zstd's bound on the compressed size of `n` bytes (ZSTD_COMPRESSBOUND).
    pub fn compress_bound(n: usize) -> usize {
        let margin = if n < 128 << 10 {
            ((128 << 10) - n) >> 11
        } else {
            0
        };
        n + (n >> 8) + margin
    }

    /// A buffer that decompressed bytes are written to (zstd_safe's), at
    /// the cursor's position for a cursor.  Unlike zstd_safe's, it grows
    /// as needed.
    pub trait WriteBuf {
        /// Writes `b` and returns its length.
        fn put(&mut self, b: &[u8]) -> usize;
    }

    impl WriteBuf for Vec<u8> {
        fn put(&mut self, b: &[u8]) -> usize {
            self.extend_from_slice(b);
            b.len()
        }
    }

    impl WriteBuf for std::io::Cursor<&mut Vec<u8>> {
        fn put(&mut self, b: &[u8]) -> usize {
            let pos = self.position() as usize;
            let v = self.get_mut();
            v.truncate(pos);
            v.extend_from_slice(b);
            self.set_position((pos + b.len()) as u64);
            b.len()
        }
    }

    impl WriteBuf for std::io::Cursor<Vec<u8>> {
        fn put(&mut self, b: &[u8]) -> usize {
            let pos = self.position() as usize;
            let v = self.get_mut();
            v.truncate(pos);
            v.extend_from_slice(b);
            self.set_position((pos + b.len()) as u64);
            b.len()
        }
    }
}

pub mod bulk {
    //! The zstd crate's bulk API.

    use std::io;
    use std::marker::PhantomData;

    use crate::zstd_safe::WriteBuf;

    /// Decompresses whole buffers.
    #[derive(Default)]
    pub struct Decompressor<'a>(PhantomData<&'a ()>);

    impl Decompressor<'_> {
        pub fn new() -> io::Result<Self> {
            Ok(Decompressor(PhantomData))
        }

        /// Decompresses the frames of `source` into `destination` and
        /// returns the number of bytes written.
        pub fn decompress_to_buffer<C: WriteBuf + ?Sized>(
            &mut self,
            source: &[u8],
            destination: &mut C,
        ) -> io::Result<usize> {
            Ok(destination.put(&crate::decode(source)?))
        }

        /// Decompresses `data`, which must decompress to at most
        /// `capacity` bytes.
        pub fn decompress(&mut self, data: &[u8], capacity: usize) -> io::Result<Vec<u8>> {
            let out = crate::decode(data)?;
            if out.len() > capacity {
                return Err(io::Error::other("Destination buffer is too small"));
            }
            Ok(out)
        }
    }

    /// Compresses whole buffers; here, refuses to.
    pub struct Compressor<'a>(PhantomData<&'a ()>);

    impl Compressor<'_> {
        pub fn new(_level: i32) -> io::Result<Self> {
            Ok(Compressor(PhantomData))
        }

        pub fn compress_to_buffer<C: WriteBuf + ?Sized>(
            &mut self,
            _source: &[u8],
            _destination: &mut C,
        ) -> io::Result<usize> {
            Err(crate::no_compression())
        }

        pub fn compress(&mut self, _data: &[u8]) -> io::Result<Vec<u8>> {
            Err(crate::no_compression())
        }
    }

    /// Decompresses `data`, which must decompress to at most `capacity`
    /// bytes.
    pub fn decompress(data: &[u8], capacity: usize) -> io::Result<Vec<u8>> {
        Decompressor::new()?.decompress(data, capacity)
    }
}

pub mod stream {
    //! The zstd crate's streaming API: decoding only.

    pub mod read {
        use std::io::{self, BufRead, Cursor, Read};
        use std::marker::PhantomData;

        /// Reads the decompressed bytes of a reader of zstd frames.  It
        /// decompresses them all when it's made (the inputs here are
        /// Arrow IPC buffers, whose sizes are known).
        pub struct Decoder<'a, R> {
            out: Cursor<Vec<u8>>,
            _r: PhantomData<(&'a (), R)>,
        }

        impl<'a, R: BufRead> Decoder<'a, R> {
            pub fn with_buffer(mut reader: R) -> io::Result<Self> {
                let mut src = Vec::new();
                reader.read_to_end(&mut src)?;
                Ok(Decoder {
                    out: Cursor::new(crate::decode(&src)?),
                    _r: PhantomData,
                })
            }
        }

        impl<R> Read for Decoder<'_, R> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.out.read(buf)
            }
        }
    }
}

/// The compression levels zstd takes (zstd's, though this one doesn't
/// compress).
pub fn compression_level_range() -> std::ops::RangeInclusive<i32> {
    -(1 << 17)..=22
}

/// Decompresses every frame of `source`.
pub fn decode_all<R: io::Read>(mut source: R) -> io::Result<Vec<u8>> {
    let mut src = Vec::new();
    source.read_to_end(&mut src)?;
    crate::decode(&src)
}

#[cfg(test)]
mod tests {
    #[test]
    fn content_size() {
        // A frame of "hello" from `zstd -c`: single segment, 1-byte size.
        let frame = [
            0x28, 0xb5, 0x2f, 0xfd, 0x20, 0x05, 0x29, 0x00, 0x00, b'h', b'e', b'l', b'l', b'o',
        ];
        assert_eq!(
            super::zstd_safe::get_frame_content_size(&frame),
            Ok(Some(5))
        );
        assert_eq!(super::decode_all(&frame[..]).unwrap(), b"hello");
    }

    // The lines that testdata/lines2.zst holds twice, in two frames made by
    // the zstd command (zstd -19 --no-check, then zstd -3 --check).
    fn lines() -> Vec<u8> {
        let mut out = String::new();
        for i in 0..1000u64 {
            out += &format!(
                "line {i}: value {} {}\n",
                i * i % 977,
                "abc".repeat((i % 7) as usize)
            );
        }
        out.into_bytes()
    }

    #[test]
    fn frames() {
        let data = include_bytes!("../testdata/lines2.zst");
        let want = [lines(), lines()].concat();
        assert_eq!(super::decode_all(&data[..]).unwrap(), want);
        assert_eq!(super::bulk::decompress(data, want.len()).unwrap(), want);
        let mut got = Vec::new();
        let mut r = super::stream::read::Decoder::with_buffer(&data[..]).unwrap();
        std::io::Read::read_to_end(&mut r, &mut got).unwrap();
        assert_eq!(got, want);
    }
}
