//! The types of JSON and CSV files that SQL names, which the file typers
//! of the `super` command and of the WebAssembly build share.
//!
//! SQL needs the columns of its tables to bind names and to expand `*`.
//! Go types these files only with `-static` (see port/DIVERGENCES.md).

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use superdb::{Context, Field, Fuser, Type};
use superdb_sio::anyio::{self, BoxReader, Input, ReaderOpts, Source};

/// The most bytes of a JSON file, decompressed, that are read to find its
/// type when SQL names it.
pub const MAX_JSON_SCAN: u64 = 100_000_000;

/// The most work, as [`FuseWork`] estimates it, spent fusing the types of a
/// JSON file's values when SQL names it.  A file can be small and still have
/// a type that's costly to fuse, e.g., one whose objects have IDs as keys.
pub const MAX_TYPE_WORK: u64 = 10_000_000;

/// How much of a JSON file is read, and how complex its type may be, to find
/// the type when SQL names it.  The files that a glob matches share the limits
/// (see [`Budget`]).
#[derive(Clone, Copy, Debug)]
pub struct ScanLimits {
    pub bytes: u64,
    pub type_work: u64,
}

impl Default for ScanLimits {
    fn default() -> ScanLimits {
        ScanLimits {
            bytes: MAX_JSON_SCAN,
            type_work: MAX_TYPE_WORK,
        }
    }
}

/// What finding the types of the files that one SQL FROM names may take, and
/// has taken so far.  The JSON files that a glob matches are limited as one
/// file with all of their values would be.
#[derive(Default)]
pub struct Budget {
    pub limits: ScanLimits,
    /// The bytes of JSON read.
    bytes: u64,
    /// The context of the types below.
    rctx: Context,
    seen: HashSet<Type>,
    /// The work of fusing the types in `seen`.
    work: FuseWork,
    /// The work of fusing them again for files that share some of them.
    again: u64,
    /// The type of a file by the types of its values.
    fused: HashMap<Vec<Type>, FileType>,
}

impl Budget {
    pub fn new(limits: ScanLimits) -> Budget {
        Budget {
            limits,
            ..Budget::default()
        }
    }

    fn over_work(&self) -> bool {
        self.work.total + self.again > self.limits.type_work
    }
}

/// The fused type of files of types `types`, or none if it's too complex.
#[allow(clippy::mutable_key_type)]
pub fn fuse_files(sctx: &Context, types: &[Type], limited: bool) -> Result<Option<Type>, String> {
    let mut fuser = Fuser::new(sctx);
    let mut work = FuseWork::default();
    let mut seen = HashSet::new();
    for t in types {
        if !seen.insert(t) {
            continue;
        }
        work.add(t);
        if limited && seen.len() > 1 && work.total > MAX_TYPE_WORK {
            return Ok(None);
        }
    }
    for t in types {
        fuser.fuse(t).map_err(|e| e.to_string())?;
    }
    Ok(fuser.fused_type())
}

/// What a file typer knows of the type of an input's values.
#[derive(Clone, Debug, PartialEq)]
pub enum FileType {
    Known(Type),
    /// The type of a JSON file that was scanned only because SQL names it.
    Scanned(Type),
    Unknown(Untyped),
}

/// Why an input's type isn't known.
#[derive(Clone, Debug, PartialEq)]
pub enum Untyped {
    /// A JSON file larger than the limit: its size or, if it's gzipped,
    /// the limit that its decompressed size is over.
    Big { size: u64, gzipped: bool },
    /// An input that's typed only by reading all of it into memory:
    /// standard input, a named pipe, a URL or a cloud object.
    Once,
    /// A file that a pipe `from` names, and whether a SQL FROM that named
    /// it would find its type.
    Pipe { sql: bool },
    /// As `Pipe`, for a file given as a command-line argument, and whether
    /// `-static` would find its type.
    Argument { sql: bool, static_: bool },
    /// As `Pipe`, for a file named by an expression.
    Expr { sql: bool },
    /// The files that match the glob pattern of a pipe `from`.
    Glob(String),
    /// The files that match a glob in SQL, because of what `name` says: one
    /// of them or, if it's the glob pattern, all of them together.
    InGlob { name: String, why: Box<Untyped> },
    /// JSON files that share a [`Budget`] have more data than its limit:
    /// their size, if they weren't read to find out.
    BigTogether(Option<u64>),
    /// Files that share a [`Budget`] have types that together are too
    /// complex.
    ComplexTogether,
    /// A file in this format, whose type isn't looked for.
    Format(String),
    /// A gzipped BSUP file, whose type can't be read from its end.
    GzippedBsup,
    /// A file whose values have too many different types, or types too
    /// large, to fuse.
    Complex,
    /// An input that would have to be read, by a command that doesn't type
    /// inputs (`super db`).
    NoTyper,
    /// `-dynamic` was given.
    Dynamic,
    /// The input has no values.
    Empty,
    /// The input has this error, which the query reports when it reads
    /// the input.
    Invalid(String),
}

/// The type of a CSV or TSV file from its header.  A column's type isn't
/// known without reading all of its values.
pub fn csv_type(sctx: &Context, reader: &mut BoxReader) -> FileType {
    let typ = reader
        .header()
        .map_err(|e| e.to_string())
        .and_then(|names| {
            let fields = names.unwrap_or_default().into_iter();
            sctx.lookup_type_record(fields.map(|n| Field::new(n, Type::ANY)).collect())
                .map_err(|e| e.to_string())
        });
    match typ {
        Ok(typ) => FileType::Known(typ),
        Err(e) => FileType::Unknown(Untyped::Invalid(e)),
    }
}

/// The fused type of the values of a JSON file if finding it is within
/// what's left of `budget`.  `size` is the file's size, and `open` opens it,
/// decompressed.
pub fn json_type(
    sctx: &Context,
    opts: &ReaderOpts,
    size: u64,
    gzipped: bool,
    budget: &mut Budget,
    open: impl FnOnce() -> Result<Input, String>,
) -> Result<FileType, String> {
    let limit = budget.limits.bytes;
    if !gzipped && size > limit {
        return Ok(FileType::Unknown(Untyped::Big { size, gzipped }));
    }
    let left = Arc::new(AtomicU64::new(limit - budget.bytes));
    let over = Arc::new(AtomicBool::new(false));
    let r: Box<dyn Read + Send> = match open()?.into_source() {
        Source::Seek(r) => Box::new(r),
        Source::Stream(r) => r,
    };
    let input = Input::from_reader(Limited {
        r,
        left: left.clone(),
        over: over.clone(),
    });
    let mut opts = opts.clone();
    opts.format = "json".into();
    let rctx = budget.rctx.clone();
    let typ = anyio::new_reader(&rctx, input, &opts)
        .map_err(|e| e.to_string())
        .and_then(|mut r| fuse_scan(sctx, &mut r, budget));
    let shared = budget.bytes > 0;
    budget.bytes = limit - left.load(Ordering::Relaxed);
    if over.load(Ordering::Relaxed) {
        if shared {
            return Ok(FileType::Unknown(Untyped::BigTogether(None)));
        }
        let size = if gzipped { limit } else { size };
        return Ok(FileType::Unknown(Untyped::Big { size, gzipped }));
    }
    Ok(typ.unwrap_or_else(|e| FileType::Unknown(Untyped::Invalid(e))))
}

/// The type of the values of `reader` (created in the budget's context) if
/// fusing their types is within the budget.
#[allow(clippy::mutable_key_type)]
fn fuse_scan(
    sctx: &Context,
    reader: &mut BoxReader,
    budget: &mut Budget,
) -> Result<FileType, String> {
    // The work for this file alone.
    let mut work = FuseWork::default();
    let mut seen = HashSet::new();
    let mut again = false;
    let mut types = Vec::new();
    while let Some(v) = reader
        .read()
        .map_err(|e| superdb_runtime::exec::sio_error(e).to_string())?
    {
        let t = v.try_typ(&budget.rctx).map_err(|e| e.to_string())?;
        if !seen.insert(t.clone()) {
            continue;
        }
        work.add(&t);
        if work.total > budget.limits.type_work {
            return Ok(FileType::Unknown(Untyped::Complex));
        }
        if budget.seen.insert(t.clone()) {
            budget.work.add(&t);
            if budget.over_work() {
                return Ok(FileType::Unknown(Untyped::ComplexTogether));
            }
        } else {
            again = true;
        }
        types.push(t);
    }
    if let Some(typ) = budget.fused.get(&types) {
        return Ok(typ.clone());
    }
    if again {
        budget.again += work.fusing();
        if budget.over_work() {
            return Ok(FileType::Unknown(Untyped::ComplexTogether));
        }
    }
    let mut fuser = Fuser::new(sctx);
    for t in &types {
        fuser.fuse(t).map_err(|e| e.to_string())?;
    }
    let typ = match fuser.fused_type() {
        Some(typ) => FileType::Scanned(typ),
        None => FileType::Unknown(Untyped::Empty),
    };
    budget.fused.insert(types, typ.clone());
    Ok(typ)
}

/// An estimate, made before fusing them, of the work and the memory that a
/// [`Fuser`] takes to fuse types.
///
/// Fusing a record type looks up each of its fields in the fused record and
/// makes a new record type as wide as that one, and ordering the fields of
/// the fused record takes the square of its width.  So the records at one
/// path of the values, `n` of them with `f` fields in all that have `w`
/// different names, cost `w * (n + f/16 + w/16) + 24*n`, and an array costs
/// 24.
///
/// The values themselves cost `w * w * (n + 8) / 32` more, for the query:
/// `SELECT *` evaluates every column for each type of value and outputs a
/// vector for each, and compiling it takes the square of the number of
/// columns.  The weights are from measurements, where a unit took up to 0.5
/// us and 120 bytes.
#[derive(Default)]
struct FuseWork {
    paths: Vec<PathWork>,
    total: u64,
}

/// The records found so far at a path.
#[derive(Default)]
struct PathWork {
    /// The path of each field.
    fields: HashMap<String, usize>,
    /// The path of the elements of the arrays at this path, or of the keys
    /// and the values of its maps.
    elems: [Option<usize>; 2],
    n: u64,
    f: u64,
}

impl PathWork {
    fn cost(&self, is_value: bool) -> u64 {
        let w = self.fields.len() as u64;
        let query = if is_value {
            w * w * (self.n + 8) / 32
        } else {
            0
        };
        w * (self.n + self.f / 16 + w / 16) + 24 * self.n + query
    }
}

impl FuseWork {
    fn add(&mut self, t: &Type) {
        if self.paths.is_empty() {
            self.paths.push(PathWork::default());
        }
        // A type can be too deep for recursion.
        let mut todo = vec![(0, t)];
        while let Some((at, t)) = todo.pop() {
            match t {
                Type::Record(fields) => {
                    let mut p = std::mem::take(&mut self.paths[at]);
                    self.total -= p.cost(at == 0);
                    p.n += 1;
                    p.f += fields.len() as u64;
                    for f in fields.iter() {
                        let next = match p.fields.get(&f.name) {
                            Some(&next) => next,
                            None => {
                                let next = self.new_path();
                                p.fields.insert(f.name.to_string(), next);
                                next
                            }
                        };
                        todo.push((next, &f.ty));
                    }
                    self.total += p.cost(at == 0);
                    self.paths[at] = p;
                }
                Type::Array(x) | Type::Set(x) => {
                    self.total += 24;
                    todo.push((self.elem(at, 0), x));
                }
                Type::Map(kv) => {
                    todo.push((self.elem(at, 0), &kv.0));
                    todo.push((self.elem(at, 1), &kv.1));
                }
                Type::Union(types) => todo.extend(types.iter().map(|t| (at, t))),
                Type::Option(x) | Type::Error(x) | Type::Super(x) => todo.push((at, x)),
                _ => {}
            }
        }
    }

    /// The part of the total that's for fusing, not for the query.
    fn fusing(&self) -> u64 {
        let query = |p: &PathWork| p.cost(true) - p.cost(false);
        self.total - self.paths.first().map_or(0, query)
    }

    fn new_path(&mut self) -> usize {
        self.paths.push(PathWork::default());
        self.paths.len() - 1
    }

    fn elem(&mut self, at: usize, i: usize) -> usize {
        if let Some(p) = self.paths[at].elems[i] {
            return p;
        }
        let p = self.new_path();
        self.paths[at].elems[i] = Some(p);
        p
    }
}

/// Fuses the types of the values of `reader` (created in `rctx`) into a
/// type of `sctx`.
pub fn fuse_values(
    sctx: &Context,
    rctx: &Context,
    reader: &mut BoxReader,
) -> Result<Option<Type>, String> {
    let mut fuser = Fuser::new(sctx);
    loop {
        match reader.read() {
            Ok(Some(v)) => {
                let t = v.try_typ(rctx).map_err(|e| e.to_string())?;
                fuser.fuse(&t).map_err(|e| e.to_string())?;
            }
            Ok(None) => return Ok(fuser.fused_type()),
            Err(e) => return Err(superdb_runtime::exec::sio_error(e).to_string()),
        }
    }
}

/// A reader that fails, and sets `over`, after more than `left` bytes, which
/// it counts down.
struct Limited<R> {
    r: R,
    left: Arc<AtomicU64>,
    over: Arc<AtomicBool>,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.r.read(buf)?;
        match self.left.load(Ordering::Relaxed).checked_sub(n as u64) {
            Some(left) => self.left.store(left, Ordering::Relaxed),
            None => {
                self.left.store(0, Ordering::Relaxed);
                self.over.store(true, Ordering::Relaxed);
                return Err(std::io::Error::other("over the limit"));
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use superdb_sio::anyio::Input;

    use super::*;

    const JSON: &str = "{\"a\":1}\n{\"b\":\"x\"}\n";

    fn bytes(bytes: u64) -> ScanLimits {
        ScanLimits {
            bytes,
            ..ScanLimits::default()
        }
    }

    fn typ(text: &str, gzipped: bool, limits: ScanLimits) -> FileType {
        let sctx = Context::new();
        let opts = ReaderOpts::default();
        let budget = &mut Budget::new(limits);
        json_type(&sctx, &opts, text.len() as u64, gzipped, budget, || {
            Ok(Input::from_bytes(text.as_bytes().to_vec()))
        })
        .unwrap()
    }

    /// The work of fusing the types of the values in `text`.
    fn work(text: &str) -> u64 {
        let rctx = Context::new();
        let input = Input::from_bytes(text.as_bytes().to_vec());
        let opts = ReaderOpts {
            format: "json".into(),
            ..ReaderOpts::default()
        };
        let mut r = anyio::new_reader(&rctx, input, &opts).unwrap();
        let mut work = FuseWork::default();
        while let Some(v) = r.read().unwrap() {
            work.add(&v.try_typ(&rctx).unwrap());
        }
        work.total
    }

    /// Small files whose types take too long, or too much memory, to fuse.
    #[test]
    fn complex_types() {
        let lines = |n, line: &dyn Fn(usize) -> String| (0..n).map(line).collect::<String>();
        let wide = |n, val: &str| {
            let fields: Vec<String> = (0..n).map(|i| format!("\"c{i}\":{val}")).collect();
            format!("{{{}}}", fields.join(","))
        };
        for (what, text) in [
            (
                "keys",
                lines(4000, &|i| format!("{{\"id\":1,\"k{i}\":1}}\n")),
            ),
            (
                "nested keys",
                lines(4000, &|i| format!("{{\"m\":{{\"id\":1,\"k{i}\":1}}}}\n")),
            ),
            (
                "keys in arrays",
                lines(4000, &|i| {
                    format!("{{\"a\":[{{\"k{i}\":1}},{{\"id\":1}}]}}\n")
                }),
            ),
            ("one wide record", wide(10_000, "1")),
            ("wide records in one", wide(20, &wide(3000, "1"))),
            (
                "deep arrays",
                lines(1000, &|i| "[".repeat(i) + "1" + &"]".repeat(i) + "\n"),
            ),
            (
                "deep records",
                lines(1000, &|i| "{\"a\":".repeat(i) + "1" + &"}".repeat(i) + "\n"),
            ),
        ] {
            assert_eq!(
                typ(&text, false, ScanLimits::default()),
                FileType::Unknown(Untyped::Complex),
                "{what}"
            );
        }
        // SELECT * takes 12 seconds and 2 GB for these keys, but not when
        // the record they're in is itself a column.
        let known = |text: &str| {
            matches!(
                typ(text, false, ScanLimits::default()),
                FileType::Scanned(_)
            )
        };
        assert!(!known(&lines(900, &|i| format!(
            "{{\"id\":1,\"k{i}\":1}}\n"
        ))));
        assert!(known(&lines(900, &|i| format!(
            "{{\"m\":{{\"id\":1,\"k{i}\":1}}}}\n"
        ))));
        assert!(known(&wide(4000, "1")));
        // Values of a few types cost nothing, however many there are.
        let text = lines(20_000, &|i| format!("{{\"id\":{i},\"k{}\":1}}\n", i % 20));
        assert!(matches!(
            typ(&text, false, ScanLimits::default()),
            FileType::Scanned(_)
        ));
    }

    #[test]
    fn type_work_limit() {
        let work = work(JSON);
        assert!(work > 0);
        for (type_work, known) in [(work, true), (work - 1, false)] {
            let limits = ScanLimits {
                type_work,
                ..ScanLimits::default()
            };
            assert_eq!(
                matches!(typ(JSON, false, limits), FileType::Scanned(_)),
                known
            );
        }
    }

    #[test]
    fn limit() {
        let size = JSON.len() as u64;
        for gzipped in [false, true] {
            assert!(matches!(
                typ(JSON, gzipped, bytes(size)),
                FileType::Scanned(_)
            ));
            let size = if gzipped { size - 1 } else { size };
            assert_eq!(
                typ(JSON, gzipped, bytes(JSON.len() as u64 - 1)),
                FileType::Unknown(Untyped::Big { size, gzipped })
            );
        }
    }

    /// The types of files whose text is `texts`, typed with one budget.
    fn typ_together(texts: &[&str], limits: ScanLimits) -> Vec<FileType> {
        let sctx = Context::new();
        let mut budget = Budget::new(limits);
        let typ = |text: &&str| {
            let input = || Ok(Input::from_bytes(text.as_bytes().to_vec()));
            let (opts, size) = (ReaderOpts::default(), text.len() as u64);
            json_type(&sctx, &opts, size, false, &mut budget, input).unwrap()
        };
        texts.iter().map(typ).collect()
    }

    #[test]
    fn files_share_bytes() {
        let size = JSON.len() as u64;
        let known = |t: &FileType| matches!(t, FileType::Scanned(_));
        let types = typ_together(&[JSON, JSON, JSON], bytes(3 * size));
        assert!(types.iter().all(known));
        let types = typ_together(&[JSON, JSON, JSON], bytes(3 * size - 1));
        assert!(types[..2].iter().all(known));
        let over = FileType::Unknown(Untyped::BigTogether(None));
        assert_eq!(types[2], over);
        // A file that's too big by itself says so.
        let big = Untyped::Big {
            size: 2 * size,
            gzipped: false,
        };
        let types = typ_together(&[JSON, &JSON.repeat(2)], bytes(2 * size - 1));
        assert_eq!(types[1], FileType::Unknown(big));
    }

    /// Files of the same types cost no more than one, those of new types what
    /// one file of them all would, and those that share some types their own
    /// work besides.
    #[test]
    fn files_share_type_work() {
        let (a, b, ab) = ("{\"a\":1}\n", "{\"b\":1}\n", "{\"a\":1}\n{\"b\":1}\n");
        let limit = |type_work| ScanLimits {
            type_work,
            ..ScanLimits::default()
        };
        let over = FileType::Unknown(Untyped::ComplexTogether);
        let typed = |texts: &[&str], type_work| {
            let types = typ_together(texts, limit(type_work));
            let n = types.iter().filter(|t| **t == over).count();
            assert!(n == 0 || *types.last().unwrap() == over);
            n == 0
        };
        assert!(typed(&[a; 100], work(a)));
        assert!(typed(&[a, b], work(ab)));
        assert!(!typed(&[a, b], work(ab) - 1));
        assert!(typed(&[ab, ab], work(ab)));
        assert!(!typed(&[a, ab], work(ab)));
        assert!(typed(&[a, ab], 2 * work(ab)));
    }

    #[test]
    fn big_file_isnt_opened() {
        let opts = ReaderOpts::default();
        let budget = &mut Budget::new(bytes(10));
        let t = json_type(&Context::new(), &opts, 11, false, budget, || {
            panic!("opened a file over the limit")
        });
        let want = Untyped::Big {
            size: 11,
            gzipped: false,
        };
        assert_eq!(t.unwrap(), FileType::Unknown(want));
    }

    /// A file that grows past the limit after its size is checked.
    #[test]
    fn growing_file() {
        let t = json_type(
            &Context::new(),
            &ReaderOpts::default(),
            5,
            false,
            &mut Budget::new(bytes(10)),
            || Ok(Input::from_bytes(JSON.as_bytes().to_vec())),
        );
        assert!(matches!(t.unwrap(), FileType::Unknown(Untyped::Big { .. })));
    }

    #[test]
    fn empty_and_invalid() {
        assert_eq!(
            typ("", false, bytes(100)),
            FileType::Unknown(Untyped::Empty)
        );
        let FileType::Unknown(Untyped::Invalid(e)) = typ("{\"a\":1}\n{\"a\"", false, bytes(100))
        else {
            panic!("not invalid");
        };
        assert_eq!(e, "line 2: invalid JSON value");
    }
}
