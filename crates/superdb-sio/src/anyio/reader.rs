//! Readers by format name and format detection (Go's
//! `sio/anyio/{reader,lookup}.go`).

use std::io::{BufReader, Read};

use superdb::{Context, Value};

use superdb_vector::projection::Projection;

use super::input::{Input, Source, Track, read_full, read_line, read_up_to};
use crate::util::go_quote;
use crate::{
    Error, Reader, VecReader, VecValues, arrowio, csvio, jsonio, lineio, parquetio, supio, zeekio,
};

/// The options of a reader (Go's `anyio.ReaderOpts`, without the
/// progress, and with only the projection of the pushdown, which only
/// the Parquet reader uses here: the runtime reads BSUP itself).
#[derive(Clone, Debug)]
pub struct ReaderOpts {
    /// The format name (`-i`): "auto" to detect it, or one of "arrows",
    /// "bsup", "csv", "json", "line", "parquet", "sup", "tsv" and "zeek".
    pub format: String,
    pub csv: csvio::ReaderOpts,
    /// Limits the values in a batch of JSON input (`-inputcap`).  Zero is
    /// the default.
    pub input_cap: usize,
    pub json: jsonio::ReaderOpts,
    /// The data the query needs (Go's `Pushdown.Projection`), which picks
    /// the columns the Parquet reader reads.
    pub projection: Projection,
    /// The threads the Parquet reader decodes row groups on (Go's
    /// `ConcurrentReaders`, for Parquet).  Zero is one.
    pub parquet_readers: usize,
    /// The number of threads that decode the frames of a BSUP input
    /// (Go's `ConcurrentReaders`), which the runtime's BSUP reader uses.
    /// One, the default (as in Go's `anyio.NewReader`), decodes them on
    /// the thread that reads the input.  See
    /// [`default_concurrent_readers`].
    pub concurrent_readers: usize,
}

/// The number of concurrent readers with which the `super` command reads
/// BSUP inputs: the number of physical CPU cores this process may use.
///
/// Go's default is `GOMAXPROCS`, the number of logical CPUs, which counts
/// each hyper-threaded core twice.  Decoding frames gains no time from a
/// core's second thread but takes more CPU time (two threads on a core
/// each run slower), so Rust counts cores (see DIVERGENCES).  Where the
/// cores can't be counted, it's the number of logical CPUs.
pub fn default_concurrent_readers() -> usize {
    static READERS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *READERS.get_or_init(|| {
        let logical = std::thread::available_parallelism().map_or(1, |n| n.get());
        physical_cores().map_or(logical, |cores| cores.clamp(1, logical))
    })
}

/// The number of physical cores this process may run on: on Linux, the
/// cores of the CPUs in its affinity mask; on macOS, the machine's
/// (`sysctl hw.physicalcpu`); `None` elsewhere or if they can't be read.
#[cfg(target_os = "linux")]
fn physical_cores() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    linux_cores(&status, std::path::Path::new("/sys/devices/system/cpu"))
}

#[cfg(target_os = "macos")]
fn physical_cores() -> Option<usize> {
    let mut cores: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is a NUL-terminated string, and the result is
    // written to `cores`, of `size` bytes.
    let r = unsafe {
        libc::sysctlbyname(
            c"hw.physicalcpu".as_ptr(),
            (&raw mut cores).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (r == 0 && cores > 0).then_some(cores as usize)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn physical_cores() -> Option<usize> {
    None
}

/// The number of cores of the CPUs in `Cpus_allowed_list` of `status`
/// (`/proc/self/status`), by the CPUs that share each one's core, from
/// `cpu<N>/topology/thread_siblings_list` in `sys`; `None` if any is
/// missing.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_cores(status: &str, sys: &std::path::Path) -> Option<usize> {
    let allowed = status
        .lines()
        .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))?;
    let mut cores = std::collections::HashSet::new();
    for cpu in cpu_list(allowed.trim())? {
        // The CPUs that share this CPU's core, the same for each of them.
        let path = sys.join(format!("cpu{cpu}/topology/thread_siblings_list"));
        cores.insert(std::fs::read_to_string(path).ok()?.trim().to_string());
    }
    (!cores.is_empty()).then_some(cores.len())
}

/// The CPUs of a Linux CPU list, e.g. `0-3,8-11`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn cpu_list(list: &str) -> Option<Vec<usize>> {
    let mut cpus = Vec::new();
    for part in list.split(',') {
        match part.split_once('-') {
            Some((lo, hi)) => cpus.extend(lo.parse::<usize>().ok()?..=hi.parse::<usize>().ok()?),
            None => cpus.push(part.parse().ok()?),
        }
    }
    Some(cpus)
}

impl Default for ReaderOpts {
    fn default() -> ReaderOpts {
        ReaderOpts {
            format: "auto".into(),
            csv: csvio::ReaderOpts::default(),
            input_cap: 0,
            json: jsonio::ReaderOpts::default(),
            projection: Projection::all(),
            parquet_readers: 1,
            concurrent_readers: 1,
        }
    }
}

/// A reader of an input, which owns it and reads it as values are read.
pub type BoxReader = Box<dyn Reader + Send>;

/// A reader of an input's vectors (the Parquet and Arrow readers).
pub type BoxVecReader = Box<dyn VecReader>;

/// Go's `anyio.NewReader`: a reader of `input` in `opts.format`, or, if
/// that's "auto", in the format detected.  Types are created in `sctx`
/// (except by the JSON reader, which has a context of its own).
pub fn new_reader(sctx: &Context, input: Input, opts: &ReaderOpts) -> Result<BoxReader, Error> {
    if opts.format.is_empty() {
        return Err(Error::new("file format required"));
    }
    if opts.format != "auto" {
        return lookup_reader(sctx, input, opts);
    }
    detect(sctx, input, opts).map(|o| into_values(o, opts))
}

/// A reader of the values of an input that detection opened.
fn into_values(o: Opened, opts: &ReaderOpts) -> BoxReader {
    match o {
        Opened::Values(r) => r,
        Opened::Vectors(r) => Box::new(VecValues::new(r)),
        Opened::Json(input) => Box::new(json_reader(input, opts)),
        Opened::Bsup(_) => unreachable!("detection opens BSUP as values"),
    }
}

/// [`new_reader`], also returning the format read: `opts.format`, or the
/// format detected if that's "auto".  (The `super` command uses it to
/// learn whether an input's format knows its type, as Go's `sio.Typer`.)
pub fn new_reader_with_format(
    sctx: &Context,
    input: Input,
    opts: &ReaderOpts,
) -> Result<(BoxReader, String), Error> {
    if opts.format.is_empty() {
        return Err(Error::new("file format required"));
    }
    if opts.format != "auto" {
        return lookup_reader(sctx, input, opts).map(|r| (r, opts.format.clone()));
    }
    detect_named(sctx, input, opts).map(|(r, f)| (into_values(r, opts), f.to_string()))
}

/// An input opened by [`open`]: a reader of its values or, for BSUP and
/// JSON, the input itself, which the runtime reads into vectors (as Go's
/// `bsupio` reader loads column frames and its `jsonio` reader parses
/// JSON straight into vectors).
pub enum Opened {
    /// A reader of the values.
    Values(BoxReader),
    /// A reader of vectors (Parquet and Arrow).
    Vectors(BoxVecReader),
    /// A BSUP input.
    Bsup(Input),
    /// A JSON input, after any byte order mark (see
    /// [`crate::jsonio::Stream`] and [`crate::jsonio::VectorBuilder`]).
    Json(Input),
}

/// [`new_reader`], except that a BSUP or JSON input, whether its format is
/// given or detected, is returned as is.
pub fn open(sctx: &Context, input: Input, opts: &ReaderOpts) -> Result<Opened, Error> {
    match opts.format.as_str() {
        "" => Err(Error::new("file format required")),
        "bsup" => Ok(Opened::Bsup(input)),
        "json" => Ok(Opened::Json(input.skip_bom()?)),
        "auto" => {
            let mut track = Track::new(input);
            if read_bsup_header(&mut track.attempt()?)
                .and_then(|h| probe_bsup(&h))
                .is_ok()
            {
                return Ok(Opened::Bsup(track.into_input()?));
            }
            detect(sctx, track.into_input()?, opts)
        }
        "arrows" | "parquet" => lookup_vectors(sctx, input, opts).map(Opened::Vectors),
        _ => lookup_reader(sctx, input, opts).map(Opened::Values),
    }
}

/// The reader of the Arrow IPC stream or Parquet input `input`.
fn lookup_vectors(sctx: &Context, input: Input, opts: &ReaderOpts) -> Result<BoxVecReader, Error> {
    Ok(match opts.format.as_str() {
        "arrows" => Box::new(arrowio::Reader::new(sctx, input.into_read())?),
        _ => Box::new(parquetio::Reader::new(
            sctx,
            input,
            &opts.projection,
            opts.parquet_readers,
        )?),
    })
}

/// Go's `lookupReader`.  The text formats skip a leading UTF-8 byte order
/// mark.
fn lookup_reader(sctx: &Context, input: Input, opts: &ReaderOpts) -> Result<BoxReader, Error> {
    let format = opts.format.as_str();
    if format == "bsup" {
        return Ok(Box::new(bsup_reader(sctx, input)));
    }
    if format == "arrows" || format == "parquet" {
        return Ok(Box::new(VecValues::new(lookup_vectors(sctx, input, opts)?)));
    }
    let text = || input.skip_bom();
    Ok(match format {
        "csv" => Box::new(csv_reader(sctx, text()?, opts.csv.delim)),
        "json" => Box::new(json_reader(text()?, opts)),
        "line" => Box::new(lineio::Reader::new(text()?.into_buf_read())),
        "sup" => Box::new(supio::Reader::new(sctx, text()?.into_read())),
        "tsv" => Box::new(csv_reader(sctx, text()?, '\t')),
        "zeek" => Box::new(zeekio::Reader::new(sctx, text()?.into_buf_read())),
        f => return Err(Error::new(format!("no such format: \"{f}\""))),
    })
}

fn bsup_reader(sctx: &Context, input: Input) -> BsupReader {
    BsupReader {
        reader: superdb::bsup::Reader::with_context(input.into_read(), sctx.clone()),
    }
}

fn csv_reader(sctx: &Context, input: Input, delim: char) -> impl Reader + Send + use<> {
    csvio::Reader::new(sctx, input.into_buf_read(), csvio::ReaderOpts { delim })
}

fn json_reader(input: Input, opts: &ReaderOpts) -> impl Reader + Send + use<> {
    jsonio::Reader::new(input.into_read(), opts.input_cap, opts.json.clone())
}

/// Go's `bsup.ReadHeader`'s reads: the magic, then the rest of the
/// header its magic names, any read error being a "short file".  Fewer
/// bytes are returned only at the end of the input.
fn read_bsup_header(r: &mut impl Read) -> Result<Vec<u8>, String> {
    let short = |_| "short file".to_string();
    let mut b = read_up_to(r, 4).map_err(short)?;
    let size = match b.as_slice() {
        b"SUPS" => 38,
        b"SUPC" => 42,
        b"SUPR" | b"SUPX" => 26,
        _ => return Ok(b),
    };
    b.extend(read_up_to(r, size - 4).map_err(short)?);
    Ok(b)
}

/// Go's format detection, which tries bsup, parquet, arrows, zeek, JSON,
/// SUP, CSV and TSV, in that order, and fails with each format's error
/// if none matches.  Each try reads the input from its start (see
/// [`Track`]).
fn detect(sctx: &Context, input: Input, opts: &ReaderOpts) -> Result<Opened, Error> {
    detect_named(sctx, input, opts).map(|(r, _)| r)
}

/// [`detect`], also returning the name of the format detected.
fn detect_named(
    sctx: &Context,
    input: Input,
    opts: &ReaderOpts,
) -> Result<(Opened, &'static str), Error> {
    let values = |r: BoxReader| Opened::Values(r);
    let mut track = Track::new(input);
    // As in Go, a read error fails each format's detection in turn (with
    // the error in each format's wording) rather than the detection.
    let bsup_err = match read_bsup_header(&mut track.attempt()?).and_then(|h| probe_bsup(&h)) {
        Ok(()) => {
            return Ok((
                values(Box::new(bsup_reader(sctx, track.into_input()?))),
                "bsup",
            ));
        }
        Err(e) => format!("bsup: {e}"),
    };
    let parquet_err = match read_full(&mut track.attempt()?, 4) {
        Err(e) => format!("parquet: {e}"),
        Ok(magic) if magic == b"PAR1" || magic == b"PARE" => {
            // Go's isParquetStream: an input that isn't seekable is read
            // into memory, and the footer must read.
            let input = match track.into_input()?.into_source() {
                Source::Seek(r) => Input::from_seekable(r),
                Source::Stream(mut r) => {
                    let mut b = Vec::new();
                    r.read_to_end(&mut b)?;
                    Input::from_bytes(bytes::Bytes::from(b))
                }
            };
            match parquetio::Reader::open(sctx, input, &opts.projection, opts.parquet_readers) {
                Ok(r) => return Ok((Opened::Vectors(Box::new(r)), "parquet")),
                Err((e, input)) => {
                    track = Track::new(input);
                    format!("parquet: {e}")
                }
            }
        }
        Ok(_) => "parquet: invalid header".to_string(),
    };
    let arrows_err = match arrows_schema_length(&mut track.attempt()?) {
        Err(e) => format!("arrows: {e}"),
        Ok(n) if n > 1_048_576 => "arrows: schema message length exceeds 1 MiB".into(),
        // arrow-go's reader takes a message of length 0 for the end of the
        // stream.
        Ok(0) => "arrows: arrow/ipc: could not read message schema: EOF".into(),
        Ok(_) => match arrowio::reader::probe(track.attempt()?) {
            Ok(()) => {
                let r = arrowio::Reader::new(sctx, track.into_input()?.into_read())?;
                return Ok((Opened::Vectors(Box::new(r)), "arrows"));
            }
            Err(e) => format!("arrows: {e}"),
        },
    };
    // The remaining formats are text, which may begin with a byte order
    // mark.
    // (Go's readBOM, which ignores a read error.)
    let mut bom = Vec::new();
    let mut r = track.attempt()?;
    for &want in super::input::UTF8_BOM {
        let mut c = [0u8];
        if !matches!(r.read(&mut c), Ok(1)) {
            break;
        }
        bom.push(c[0]);
        if c[0] != want {
            break;
        }
    }
    if bom == super::input::UTF8_BOM {
        track = Track::new(track.into_input()?.skip_bom()?);
    }
    let zeek = |r| zeekio::Reader::new(&Context::new(), BufReader::new(r));
    let zeek_err = match matches(zeek(track.attempt()?)) {
        Ok(()) => {
            let input = track.into_input()?;
            return Ok((
                values(Box::new(zeekio::Reader::new(sctx, input.into_buf_read()))),
                "zeek",
            ));
        }
        Err(e) => format!("zeek: {e}"),
    };
    // JSON comes before SUP because the JSON reader is faster than the SUP
    // reader.  The number of values wanted is greater than one for the
    // sake of tests.
    let json_err = match is_json_stream(track.attempt()?, 10) {
        Ok(()) => return Ok((Opened::Json(track.into_input()?), "json")),
        Err(e) => format!("json: {e}"),
    };
    let sup_err = match matches(supio::Reader::new(&Context::new(), track.attempt()?)) {
        Ok(()) => {
            let input = track.into_input()?;
            return Ok((
                values(Box::new(supio::Reader::new(sctx, input.into_read()))),
                "sup",
            ));
        }
        Err(e) => format!("sup: {e}"),
    };
    let csv_err = match is_csv_stream(&mut track, ',', "csv") {
        Ok(()) => {
            return Ok((
                values(Box::new(csv_reader(sctx, track.into_input()?, ','))),
                "csv",
            ));
        }
        Err(e) => e,
    };
    let tsv_err = match is_csv_stream(&mut track, '\t', "tsv") {
        Ok(()) => {
            return Ok((
                values(Box::new(csv_reader(sctx, track.into_input()?, '\t'))),
                "tsv",
            ));
        }
        Err(e) => e,
    };
    let line_err = "line: auto-detection not supported".to_string();
    let mut msg = String::from("format detection error");
    for e in [
        arrows_err,
        bsup_err,
        csv_err,
        json_err,
        line_err,
        parquet_err,
        sup_err,
        tsv_err,
        zeek_err,
    ] {
        msg.push_str("\n\t");
        msg.push_str(&e);
    }
    Err(Error::new(msg))
}

/// Go's `bsup.Probe`: an input is BSUP if it's empty or begins with the
/// header of a row, control, or column frame with the current version and
/// sizes within Go's limits.
fn probe_bsup(b: &[u8]) -> Result<(), String> {
    if b.is_empty() {
        return Ok(());
    }
    if b.len() < 4 {
        return Err("short file".into());
    }
    // Each header's size and the (name, offset, limit) of each of its
    // size fields, which Go's header check methods test in this order.
    let (size, fields): (usize, &[(&str, usize, u64)]) = match &b[..4] {
        b"SUPS" => (
            38,
            &[
                ("super footer", 6, MAX_META_SIZE),
                ("footer fused types", 14, MAX_META_SIZE),
                ("footer zone maps", 22, MAX_META_SIZE),
                ("super frame", 30, MAX_SUPER_FRAME_SIZE),
            ],
        ),
        b"SUPC" => (
            42,
            &[
                ("column frame", 6, MAX_FRAME_SIZE),
                ("vector typedefs section", 18, MAX_META_SIZE),
                ("locators section", 26, MAX_META_SIZE),
                ("typedefs section", 34, MAX_META_SIZE),
            ],
        ),
        b"SUPR" | b"SUPX" => (
            26,
            &[
                ("row frame", 6, MAX_FRAME_SIZE),
                ("typedefs section", 18, MAX_META_SIZE),
            ],
        ),
        magic => {
            return Err(format!(
                "unknown header magic: {}",
                crate::util::sup_quote_bytes(magic)
            ));
        }
    };
    if b.len() < size {
        return Err("short file".into());
    }
    // Go's checkVersion: a version is two little-endian bytes holding the
    // major version in the upper 6 bits and the minor in the lower 10.
    let v = u16::from_le_bytes([b[4], b[5]]);
    let (major, minor) = (v >> 10, v & 0x3ff);
    let (want_major, want_minor) = (
        u16::from(superdb::bsup::VERSION_MAJOR),
        superdb::bsup::VERSION_MINOR,
    );
    if major != want_major || (want_major == 0 && minor != want_minor) {
        return Err(format!(
            "version mismatch: expected {want_major}.{want_minor}, found {major}.{minor}"
        ));
    }
    // Go's checkSize, which converts the size to an int first, so a size
    // of 2^63 or more is negative.
    for &(what, off, max) in fields {
        let size = u64::from_le_bytes(b[off..off + 8].try_into().unwrap()) as i64;
        if size < 0 || size as u64 > max {
            return Err(format!(
                "out-of-range value: {what}: found {size}, max {max}"
            ));
        }
    }
    if &b[..4] == b"SUPS" {
        return Err("file cannot begin with a super footer".into());
    }
    Ok(())
}

/// Go's `bsup.MaxMetaSize`, `MaxFrameSize` and `MaxSuperFrameSize`.
const MAX_META_SIZE: u64 = 100 * 1024 * 1024;
const MAX_FRAME_SIZE: u64 = 2 * 1024 * 1024 * 1024;
const MAX_SUPER_FRAME_SIZE: u64 = 256 * MAX_FRAME_SIZE;
/// The schema message length at the start of an Arrow IPC stream, after
/// the continuation indicator (0xffffffff) that streams from Arrow 0.15.0
/// on begin with (Go's `isArrowStream`).
fn arrows_schema_length(r: &mut impl Read) -> Result<u32, String> {
    let mut buf = read_full(r, 4)?;
    if buf == b"\xff\xff\xff\xff" {
        buf = read_full(r, 4)?;
    }
    Ok(u32::from_le_bytes(buf.try_into().unwrap()))
}

/// Go's `match(r, name, 1)`: whether the first value reads (or the input
/// has none).
fn matches(mut r: impl Reader) -> Result<(), Error> {
    r.read().map(|_| ())
}

/// Go's `isJSONStream`: whether the first `want` values of `r` (or all of
/// them, if fewer) are JSON.
fn is_json_stream(r: impl Read, want: usize) -> Result<(), Error> {
    let mut r = jsonio::ValReader::new(r);
    for _ in 0..want {
        match r.next() {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(()),
            Err(e) => return Err(Error::from(e)),
        }
    }
    Ok(())
}

/// Go's `isCSVStream`: whether the first line has the delimiter and the
/// first record reads.  Go reads the first line with `ReadSlice('\n')`,
/// so an input of one line without a newline isn't detected.
fn is_csv_stream(track: &mut Track, delim: char, name: &str) -> Result<(), String> {
    let line = read_line(track.attempt().map_err(|e| e.to_string())?)
        .map_err(|e| format!("{name}: line 1: {e}"))?;
    if line.last() != Some(&b'\n') {
        return Err(format!("{name}: line 1: EOF"));
    }
    let mut d = [0u8; 4];
    if !contains(&line, delim.encode_utf8(&mut d).as_bytes()) {
        return Err(format!(
            "{name}: line 1: delimiter {} not found",
            go_quote_rune(delim)
        ));
    }
    let r = track.attempt().map_err(|e| e.to_string())?;
    matches(csvio::Reader::new(
        &Context::new(),
        BufReader::new(r),
        csvio::ReaderOpts { delim },
    ))
    .map_err(|e| format!("{name}: {e}"))
}

fn contains(b: &[u8], pat: &[u8]) -> bool {
    b.windows(pat.len()).any(|w| w == pat)
}

/// Go's `%q` of a rune.
fn go_quote_rune(c: char) -> String {
    let mut s = String::new();
    s.push(c);
    let q = go_quote(s.as_bytes());
    let inner = &q[1..q.len() - 1];
    let inner = match inner {
        "'" => "\\'",
        "\\\"" => "\"",
        s => s,
    };
    format!("'{inner}'")
}

/// A reader of BSUP (Go's `bsupio.NewReader`, without its parallelism).
struct BsupReader {
    reader: superdb::bsup::Reader<Box<dyn Read + Send>>,
}

impl Reader for BsupReader {
    fn read(&mut self) -> Result<Option<Value>, Error> {
        Ok(self.reader.next_value()?)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn cpu_lists() {
        assert_eq!(
            super::cpu_list("0-3,8-9,12"),
            Some(vec![0, 1, 2, 3, 8, 9, 12])
        );
        assert_eq!(super::cpu_list("5"), Some(vec![5]));
        assert_eq!(super::cpu_list("x"), None);
    }

    #[test]
    fn linux_cores() {
        // Four CPUs on two cores, of which the process may use three.
        let sys = tempfile::tempdir().unwrap();
        for (cpu, siblings) in [(0, "0,2"), (1, "1,3"), (2, "0,2"), (3, "1,3")] {
            let dir = sys.path().join(format!("cpu{cpu}/topology"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("thread_siblings_list"), format!("{siblings}\n")).unwrap();
        }
        let status = "Name:\tsuper\nCpus_allowed_list:\t0-2\n";
        assert_eq!(super::linux_cores(status, sys.path()), Some(2));
        let status = "Cpus_allowed_list:\t0,2\n";
        assert_eq!(super::linux_cores(status, sys.path()), Some(1));
        // Without the list, or a CPU's siblings, the cores aren't known,
        // and the readers are the logical CPUs.
        assert_eq!(super::linux_cores("Name:\tsuper\n", sys.path()), None);
        std::fs::remove_file(sys.path().join("cpu3/topology/thread_siblings_list")).unwrap();
        assert_eq!(
            super::linux_cores("Cpus_allowed_list:\t0-3\n", sys.path()),
            None
        );
        assert_eq!(
            super::linux_cores("Cpus_allowed_list:\t0-2\n", sys.path()),
            Some(2)
        );
    }

    #[test]
    fn some_readers() {
        let n = super::default_concurrent_readers();
        assert!(n >= 1 && n <= std::thread::available_parallelism().unwrap().get());
    }

    use super::*;

    #[test]
    fn quote_rune() {
        assert_eq!(go_quote_rune(','), "','");
        assert_eq!(go_quote_rune('\t'), "'\\t'");
        assert_eq!(go_quote_rune('\''), "'\\''");
        assert_eq!(go_quote_rune('"'), "'\"'");
    }

    /// A row header with the given version and sizes.
    fn row_header(version: u16, frame: u64, typedefs: u64) -> Vec<u8> {
        let mut b = b"SUPR".to_vec();
        b.extend(version.to_le_bytes());
        b.extend(frame.to_le_bytes());
        b.extend(0u32.to_le_bytes());
        b.extend(typedefs.to_le_bytes());
        b
    }

    #[test]
    fn probe_bsup_checks_headers() {
        let v = (u16::from(superdb::bsup::VERSION_MAJOR) << 10) | superdb::bsup::VERSION_MINOR;
        assert_eq!(probe_bsup(b""), Ok(()));
        assert_eq!(probe_bsup(b"SUP"), Err("short file".into()));
        assert_eq!(
            probe_bsup(b"\xff{\r\n"),
            Err(r#"unknown header magic: "\ufffd{\r\n""#.into())
        );
        assert_eq!(probe_bsup(&row_header(v, 26, 0)), Ok(()));
        assert_eq!(
            probe_bsup(&row_header(v, 26, 0)[..25]),
            Err("short file".into())
        );
        assert_eq!(
            probe_bsup(b"SUPR is not a frame header, really\n"),
            Err(format!(
                "version mismatch: expected {}.{}, found 26.288",
                superdb::bsup::VERSION_MAJOR,
                superdb::bsup::VERSION_MINOR
            ))
        );
        assert_eq!(
            probe_bsup(&row_header(v, 1 << 40, 0)),
            Err("out-of-range value: row frame: found 1099511627776, max 2147483648".into())
        );
        assert_eq!(
            probe_bsup(&row_header(v, 26, u64::MAX)),
            Err("out-of-range value: typedefs section: found -1, max 104857600".into())
        );
        let mut footer = b"SUPS".to_vec();
        footer.extend(v.to_le_bytes());
        footer.extend([0; 32]);
        assert_eq!(
            probe_bsup(&footer),
            Err("file cannot begin with a super footer".into())
        );
    }
}
