//! The book's examples: a port of Go's `mdtest` package, which finds
//! example shell commands and SPQ queries in Markdown files and runs
//! them, checking their output and exit status.
//!
//! Examples are fenced code blocks whose info string has one of these as
//! its first word (up to the first space, as goldmark's `Language`):
//!
//! - `mdtest-input <file>`: a file written to the Markdown file's
//!   temporary directory before its tests run.
//! - `mdtest-command [dir=<dir>] [fails]`, which must be followed by an
//!   `mdtest-output [head]` block: a script run with
//!   `bash -e -o pipefail`, fed on standard input, whose combined standard
//!   output and standard error must match the output block (or, with
//!   `head`, start with it, less a trailing `...` line).  It runs in the
//!   temporary directory, or with `dir=`, in that directory of the
//!   tree.  With `fails` it must exit nonzero, and otherwise zero.
//! - `mdtest-spq [fails] [flags]`: three `#`-headed sections, an SPQ
//!   query, its input, and its expected output, run as
//!   `super -i=auto <flags> -c <query> [-]`; see [`spq_args`].
//! - `mdtest-go-example`: a Go program that must pass `go vet` in a Go
//!   super tree ([`Config::go_tree`]), and isn't run without one.
//!
//! The tests of one Markdown file run in order and share its temporary
//! directory, which is also their home directory.  Files run in
//! parallel.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
use regex::Regex;

use crate::runner::Outcome;
use crate::ztest::shell::{self, Stdin};

/// A Markdown file and the tests it contains.
#[derive(Debug)]
pub struct File {
    /// The path relative to the tree (`book/...`), with `/` separators.
    pub rel: String,
    pub inputs: BTreeMap<String, String>,
    /// The tests, or why the file didn't parse (Go fails the whole run;
    /// this runner fails the file, as one test whose id is its path).
    pub tests: Result<Vec<Test>, String>,
}

/// One test in a Markdown file.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Test {
    pub command: String,
    pub dir: String,
    pub expected: String,
    pub fails: bool,
    pub head: bool,
    /// The line of the block's info string (for an `mdtest-command`
    /// test, the command block's).
    pub line: usize,
    pub go_example: String,
    // SPQ tests.
    pub input: String,
    pub spq: String,
    /// Flags from the info string (see [`spq_args`]).
    pub flags: Vec<String>,
}

impl File {
    /// The id of the test at `line`: `<rel>:<line>`.
    pub fn test_id(&self, t: &Test) -> String {
        format!("{}:{}", self.rel, t.line)
    }
}

/// Finds the Markdown files (named `*.md`) under `root/book` that hold
/// tests, as Go's `mdtest.Load` does under its whole tree, sorted by
/// path relative to `root`.  Go's tree has no other examples, and this
/// one's other directories (target/, ztests/, node_modules/) are large.
pub fn load(root: &Path) -> io::Result<Vec<File>> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_dir() {
                walk(root, &path, out)?;
            } else if path.to_string_lossy().ends_with(".md") {
                let rel = path.strip_prefix(root).expect("under root");
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
        Ok(())
    }
    let mut rels = Vec::new();
    walk(root, &root.join("book"), &mut rels)?;
    rels.sort();
    let mut files = Vec::new();
    for rel in rels {
        let source = fs::read_to_string(root.join(&rel))?;
        let file = match parse_markdown(&source) {
            Ok((_, tests)) if tests.is_empty() => continue,
            Ok((inputs, tests)) => File {
                rel,
                inputs,
                tests: Ok(tests),
            },
            Err(e) => File {
                rel,
                inputs: BTreeMap::new(),
                tests: Err(e),
            },
        };
        files.push(file);
    }
    Ok(files)
}

struct Block {
    info: String,
    line: usize,
    content: String,
}

/// Go's `fcbInfoWords`: the info string split as mdBook splits it into
/// classes, at spaces, tabs and commas.
fn info_words(info: &str) -> Vec<&str> {
    info.split([' ', '\t', ','])
        .filter(|w| !w.is_empty())
        .collect()
}

/// Goldmark's `Language`: the info string up to its first space.
fn language(info: &str) -> &str {
    info.split(' ').next().unwrap_or("")
}

fn fenced_blocks(source: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut cur: Option<Block> = None;
    for (ev, range) in Parser::new(source).into_offset_iter() {
        match ev {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                let line = source[..range.start].matches('\n').count() + 1;
                cur = Some(Block {
                    info: info.to_string(),
                    line,
                    content: String::new(),
                });
            }
            Event::Text(t) => {
                if let Some(b) = &mut cur {
                    b.content.push_str(&t);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some(b) = cur.take() {
                    blocks.push(b);
                }
            }
            _ => {}
        }
    }
    blocks
}

/// Go's `parseMarkdown`: the inputs and tests of a Markdown file.
pub fn parse_markdown(source: &str) -> Result<(BTreeMap<String, String>, Vec<Test>), String> {
    let spq_separator = Regex::new(r"(?m:^#.*\n)+").expect("valid regexp");
    let line_err = |b: &Block, msg: &str| format!("line {}: {}", b.line, msg);
    let mut inputs = BTreeMap::new();
    let mut tests = Vec::new();
    let mut command: Option<Block> = None;
    for b in fenced_blocks(source) {
        match language(&b.info) {
            "mdtest-input" => {
                let words = info_words(&b.info);
                let Some(name) = words.get(1) else {
                    return Err("mdtest-input without file name".into());
                };
                if inputs.contains_key(*name) {
                    return Err("mdtest-input with duplicate file name".into());
                }
                inputs.insert(name.to_string(), b.content.clone());
            }
            "mdtest-command" => {
                if let Some(c) = &command {
                    return Err(line_err(c, "unpaired mdtest-command"));
                }
                command = Some(b);
            }
            "mdtest-output" => {
                let Some(c) = command.take() else {
                    return Err(line_err(&b, "unpaired mdtest-output"));
                };
                let mut t = Test {
                    command: c.content.clone(),
                    line: c.line,
                    ..Test::default()
                };
                for w in &info_words(&c.info)[1..] {
                    if let Some(d) = w.strip_prefix("dir=") {
                        t.dir = d.to_string();
                    } else if *w == "fails" {
                        t.fails = true;
                    } else {
                        let msg = format!("unknown word in mdtest-command info string: {w:?}");
                        return Err(line_err(&c, &msg));
                    }
                }
                t.expected = b.content.clone();
                if info_words(&b.info).get(1) == Some(&"head") {
                    if let Some(s) = t.expected.strip_suffix("...\n") {
                        t.expected = s.to_string();
                    }
                    t.head = true;
                }
                tests.push(t);
            }
            "mdtest-go-example" => tests.push(Test {
                go_example: b.content.clone(),
                line: b.line,
                ..Test::default()
            }),
            "mdtest-spq" => {
                let mut t = Test {
                    line: b.line,
                    ..Test::default()
                };
                for w in &info_words(&b.info)[1..] {
                    if *w == "fails" {
                        t.fails = true;
                    } else if w.starts_with('-') {
                        t.flags.push(w.to_string());
                    }
                }
                if let Err(e) = spq_args(&t.flags) {
                    return Err(line_err(&b, &format!("mdtest-spq {e}")));
                }
                if !b.content.starts_with('#') {
                    return Err(line_err(&b, "mdtest-spq content must begin with '#'"));
                }
                // Ignore sections[0], before the first separator.
                let sections: Vec<&str> = spq_separator.split(&b.content).collect();
                if sections.len() != 4 {
                    let msg = format!(
                        "mdtest-spq content has {} '#'-prefixed sections (expected 3)",
                        sections.len() - 1
                    );
                    return Err(line_err(&b, &msg));
                }
                t.spq = sections[1].to_string();
                t.input = sections[2].to_string();
                t.expected = sections[3].to_string();
                tests.push(t);
            }
            _ => {}
        }
    }
    if let Some(c) = &command {
        return Err(line_err(c, "unpaired mdtest-command"));
    }
    Ok((inputs, tests))
}

/// The kinds of super flag an `mdtest-spq` example may give (Go's
/// package `spqflags`): a name, the default flag (or "" for none), and
/// the flags of that kind.
const FLAG_KINDS: &[(&str, &str, &[&str])] = &[
    ("type checking", "-static", &["-static", "-dynamic"]),
    (
        "output format",
        "-s",
        &["-s", "-S", "-j", "-J", "-f=csv", "-f=line", "-f=tsv"],
    ),
    ("super values", "", &["-superfused"]),
];

/// Go's `spqflags.Args`: the super flags for an example whose info
/// string gives `flags`.  The result has one flag of each kind with a
/// default, the default or the flag given in its place, followed by any
/// other flags.
pub fn spq_args(flags: &[String]) -> Result<Vec<String>, String> {
    let mut given: Vec<Option<&str>> = vec![None; FLAG_KINDS.len()];
    for f in flags {
        let Some(k) = FLAG_KINDS.iter().position(|k| k.2.contains(&f.as_str())) else {
            let supported: Vec<&str> = FLAG_KINDS
                .iter()
                .flat_map(|k| k.2.iter().filter(move |f| **f != k.1).copied())
                .collect();
            return Err(format!(
                "unsupported flag {f:?} (supported flags are {})",
                supported.join(", ")
            ));
        };
        if f == FLAG_KINDS[k].1 {
            return Err(format!("flag {f:?} is the default and should be omitted"));
        }
        if let Some(g) = given[k] {
            return Err(format!(
                "flags {g:?} and {f:?} cannot both be given (each sets the {})",
                FLAG_KINDS[k].0
            ));
        }
        given[k] = Some(f);
    }
    Ok(given
        .iter()
        .zip(FLAG_KINDS)
        .filter_map(|(g, k)| g.or((!k.1.is_empty()).then_some(k.1)))
        .map(String::from)
        .collect())
}

/// How to run tests.
pub struct Config {
    /// The tree holding book/, for `dir=` tests.
    pub root: PathBuf,
    /// A Go super tree at the pin, the module `go vet` checks the Go
    /// examples in.  Without it they aren't run.
    pub go_tree: Option<PathBuf>,
    /// The `super` binary SPQ tests run.  Its directory is first in
    /// `path`.
    pub super_bin: PathBuf,
    /// The tests' `PATH`.
    pub path: String,
    pub jobs: usize,
    pub timeout: Duration,
}

/// Go's `Test.Run`: runs `t` with `dir` as its home directory and, unless
/// `t.dir` is set, its working directory.
pub fn run_test(t: &Test, dir: &Path, cfg: &Config) -> Result<(), String> {
    if !t.go_example.is_empty() {
        let tree = cfg.go_tree.as_deref().ok_or(GO_UNAVAILABLE)?;
        return vet_go_example(&t.go_example, tree, cfg);
    }
    let mut stdin = None;
    let mut cmd;
    if !t.spq.is_empty() {
        cmd = Command::new(&cfg.super_bin);
        cmd.arg("-i=auto")
            .args(spq_args(&t.flags)?)
            .arg("-c")
            .arg(&t.spq);
        if !t.input.trim().is_empty() {
            cmd.arg("-");
            stdin = Some(Stdin::Bytes(t.input.clone().into_bytes()));
        }
    } else {
        cmd = Command::new("bash");
        cmd.args(["-e", "-o", "pipefail"]);
        stdin = Some(Stdin::Bytes(t.command.clone().into_bytes()));
    }
    cmd.current_dir(if t.dir.is_empty() {
        dir.to_path_buf()
    } else {
        cfg.root.join(&t.dir)
    });
    cmd.env_clear();
    for (k, v) in shell::env_for_home_dir_and_path(dir, &cfg.path) {
        cmd.env(k, v);
    }
    let res = shell::run_command_combined(cmd, stdin, cfg.timeout)?;
    check_output(t, &res.stdout, res.error, res.timed_out)
}

/// Checks a test's combined output and exit error (Go's wording, or
/// `None` for exit status zero) against what it expects.
fn check_output(
    t: &Test,
    out: &[u8],
    mut err: Option<String>,
    timed_out: bool,
) -> Result<(), String> {
    if t.fails && !timed_out {
        err = match err {
            Some(_) => None,
            None => Some("command succeeded unexpectedly".into()),
        };
    }
    if let Some(e) = err {
        if out.is_empty() {
            return Err(e);
        }
        return Err(format!("{e}\noutput:\n{}", String::from_utf8_lossy(out)));
    }
    let mut out = out;
    if t.head && out.len() > t.expected.len() {
        out = &out[..t.expected.len()];
    }
    if out != t.expected.as_bytes() {
        let actual = String::from_utf8_lossy(out);
        let diff = similar::TextDiff::from_lines(t.expected.as_str(), actual.as_ref())
            .unified_diff()
            .context_radius(5)
            .header("expected", "actual")
            .to_string();
        return Err(format!("expected and actual output differ:\n{diff}"));
    }
    Ok(())
}

/// What a Go example reports without a Go tree to vet it in.
pub const GO_UNAVAILABLE: &str = "the Go examples need a Go super tree to vet in: set SUPER_SRC";

/// Go's `vetGoExample`: runs `go vet` on the example in `go_tree`, the
/// module its imports name.
fn vet_go_example(src: &str, go_tree: &Path, cfg: &Config) -> Result<(), String> {
    let tmp = crate::cleanup::TempDir::new("mdtest-go").map_err(|e| e.to_string())?;
    let path = tmp.path().join("main.go");
    fs::write(&path, src).map_err(|e| e.to_string())?;
    let mut cmd = Command::new("go");
    cmd.arg("vet").arg(&path).current_dir(go_tree);
    let res = shell::run_command(cmd, None, cfg.timeout)?;
    match res.error {
        None => Ok(()),
        Some(e) if res.stderr.is_empty() => Err(e),
        Some(_) => Err(format!(
            "could not vet go example: {}",
            String::from_utf8_lossy(&res.stderr)
        )),
    }
}

/// A test of a file, or a file that failed to parse, and its id.
pub struct Case<'a> {
    pub id: String,
    pub file: &'a File,
    /// `None` for a file that failed to parse.
    pub test: Option<&'a Test>,
}

/// Selects the cases whose id passes `keep`.
pub fn cases<'a>(files: &'a [File], keep: &dyn Fn(&str) -> bool) -> Vec<Case<'a>> {
    let mut out = Vec::new();
    for f in files {
        match &f.tests {
            Err(_) => out.push(Case {
                id: f.rel.clone(),
                file: f,
                test: None,
            }),
            Ok(tests) => out.extend(tests.iter().map(|t| Case {
                id: f.test_id(t),
                file: f,
                test: Some(t),
            })),
        }
    }
    out.retain(|c| keep(&c.id));
    out
}

/// Runs `cases` and returns their outcomes in order.  The cases of one
/// file run in order, in one temporary directory holding the file's
/// inputs; files run in parallel on `cfg.jobs` threads.  `progress` is
/// called after each test.
pub fn run_all(cases: &[Case], cfg: &Config, progress: &(dyn Fn() + Sync)) -> Vec<Outcome> {
    // Group the cases by file, keeping their order, biggest group first
    // so the long files don't start last.
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, c) in cases.iter().enumerate() {
        match groups.last_mut() {
            Some(g) if std::ptr::eq(cases[g[0]].file, c.file) => g.push(i),
            _ => groups.push(vec![i]),
        }
    }
    groups.sort_by_key(|g| std::cmp::Reverse(g.len()));
    let next = AtomicUsize::new(0);
    let results: Vec<Mutex<Option<Outcome>>> = cases.iter().map(|_| Mutex::new(None)).collect();
    thread::scope(|s| {
        for _ in 0..cfg.jobs.max(1) {
            s.spawn(|| {
                while let Some(g) = groups.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let outcomes = run_file(g.iter().map(|&i| &cases[i]), cfg, progress);
                    for (&i, o) in g.iter().zip(outcomes) {
                        *results[i].lock().unwrap() = Some(o);
                    }
                }
            });
        }
    });
    results
        .into_iter()
        .map(|m| m.into_inner().unwrap().expect("every case ran"))
        .collect()
}

fn run_file<'a>(
    cases: impl Iterator<Item = &'a Case<'a>>,
    cfg: &Config,
    progress: &(dyn Fn() + Sync),
) -> Vec<Outcome> {
    let mut cases = cases.peekable();
    let file = cases.peek().expect("a nonempty group").file;
    let setup = || -> Result<crate::cleanup::TempDir, String> {
        let tmp = crate::cleanup::TempDir::new("mdtest").map_err(|e| e.to_string())?;
        for (name, content) in &file.inputs {
            fs::write(tmp.path().join(name), content).map_err(|e| format!("{name}: {e}"))?;
        }
        Ok(tmp)
    };
    let tmp = setup();
    let mut outcomes = Vec::new();
    for c in cases {
        if c.test.is_some_and(|t| !t.go_example.is_empty()) && cfg.go_tree.is_none() {
            outcomes.push(Outcome::Unavailable(GO_UNAVAILABLE.into()));
            progress();
            continue;
        }
        let res = match (&file.tests, c.test, &tmp) {
            (Err(e), _, _) => Err(e.clone()),
            (_, _, Err(e)) => Err(e.clone()),
            (Ok(_), Some(t), Ok(tmp)) => run_test(t, tmp.path(), cfg),
            (Ok(_), None, _) => unreachable!("a parsed file's cases have tests"),
        };
        outcomes.push(match res {
            Ok(()) => Outcome::Pass,
            // Lead with the file and line so errors are navigable in
            // editors.
            Err(e) => Outcome::Fail(format!("{}: {}", c.id, e)),
        });
        progress();
    }
    outcomes
}

/// Reads the pending list: lines `<id> # <owner>: <reason>`, a skip
/// list whose reasons must start with an owner (a branch or session).
pub fn read_pending_list(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let list = crate::runner::read_skip_list(path)?;
    for (id, reason) in &list {
        let owner = reason.split_once(':').map(|(o, _)| o.trim());
        if owner.is_none_or(|o| o.is_empty() || o.contains(char::is_whitespace)) {
            return Err(format!(
                "{}: {id}: a pending entry's reason must start with its owner and a colon",
                path.display()
            ));
        }
    }
    Ok(list)
}

/// Removes the entries for `ids` from the list at `path`, keeping its
/// other lines as they are.
pub fn remove_from_list(path: &Path, ids: &BTreeSet<&str>) -> Result<(), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    let kept: String = text
        .lines()
        .filter(|line| {
            let id = line.split_whitespace().next().unwrap_or("");
            line.trim_start().starts_with('#') || !ids.contains(id)
        })
        .map(|line| format!("{line}\n"))
        .collect();
    fs::write(path, kept).map_err(|e| format!("{}: {}", path.display(), e))
}

/// Removes the entries of the list at `path` (a skip or pending list)
/// that aren't in `all_ids`, and returns their ids.  A missing file has
/// none.
pub fn remove_stale(path: &Path, all_ids: &BTreeSet<&str>) -> Result<Vec<String>, String> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {}", path.display(), e)),
    };
    let stale: Vec<String> = text
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| line.split_whitespace().next())
        .filter(|id| !all_ids.contains(id))
        .map(String::from)
        .collect();
    if !stale.is_empty() {
        remove_from_list(path, &stale.iter().map(String::as_str).collect())?;
    }
    Ok(stale)
}

/// What the pass, skip and pending lists say of the examples: one on
/// the pass list passes; one on the skip list (a divergence on purpose)
/// or the pending list (waiting for another branch) fails.
pub struct Expected {
    pass: BTreeSet<String>,
    skip: BTreeMap<String, String>,
    pending: BTreeMap<String, String>,
}

impl Expected {
    /// Fails if an id is on more than one list.
    pub fn new(
        pass: BTreeSet<String>,
        skip: BTreeMap<String, String>,
        pending: BTreeMap<String, String>,
    ) -> Result<Expected, String> {
        for id in skip.keys() {
            if pass.contains(id) {
                return Err(format!("{id} is on both the pass and skip lists"));
            }
            if pending.contains_key(id) {
                return Err(format!("{id} is on both the skip and pending lists"));
            }
        }
        if let Some(id) = pending.keys().find(|id| pass.contains(*id)) {
            return Err(format!("{id} is on both the pass and pending lists"));
        }
        Ok(Expected {
            pass,
            skip,
            pending,
        })
    }

    pub fn is_skipped(&self, id: &str) -> bool {
        self.skip.contains_key(id)
    }

    pub fn is_pending(&self, id: &str) -> bool {
        self.pending.contains_key(id)
    }

    /// Whether `--check` reports a failure of `id` (it's on the pass
    /// list or on no list), so its details are worth showing.
    pub fn must_pass_or_list(&self, id: &str) -> bool {
        self.pass.contains(id) || !(self.is_skipped(id) || self.is_pending(id))
    }

    /// The problems `--check` reports besides the pass list's: an example
    /// that fails and is on no list, one on the skip or pending list that
    /// passes, and (unless `filtered`) a skip or pending entry that isn't
    /// an example in `all_ids`.  `results` are ids and whether they
    /// passed.
    pub fn check(
        &self,
        results: &[(&str, bool)],
        all_ids: &BTreeSet<&str>,
        filtered: bool,
    ) -> Vec<String> {
        let mut bad = Vec::new();
        for &(id, passed) in results {
            match (passed, self.skip.get(id), self.pending.get(id)) {
                (true, Some(_), _) => bad.push(format!(
                    "{id}: passes but is on the skip list: if the divergence is gone, \
                     take it off and run --update"
                )),
                (true, _, Some(reason)) => bad.push(format!(
                    "{id}: passes but is on the pending list ({reason}): run --update to \
                     move it to the pass list"
                )),
                (false, None, None) if !self.pass.contains(id) => bad.push(format!(
                    "{id}: fails and is on no list: fix it, or add it to the skip or \
                     pending list"
                )),
                _ => {}
            }
        }
        if !filtered {
            let listed = (self.skip.keys().map(|id| (id, "skip")))
                .chain(self.pending.keys().map(|id| (id, "pending")));
            for (id, list) in listed {
                if !all_ids.contains(id.as_str()) {
                    bad.push(format!("{id}: on the {list} list but not an example"));
                }
            }
        }
        bad
    }
}

/// A short hash of what a test does and expects, for the pass list.  A
/// command test's hash covers its file's inputs, which it may read.
pub fn test_hash(c: &Case) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let mut put = |name: &str, b: &[u8]| {
        h.update(name.as_bytes());
        h.update((b.len() as u64).to_le_bytes());
        h.update(b);
    };
    match c.test {
        None => put("unparsed", b""),
        Some(t) => {
            put("command", t.command.as_bytes());
            put("dir", t.dir.as_bytes());
            put("expected", t.expected.as_bytes());
            put("fails", &[t.fails as u8]);
            put("head", &[t.head as u8]);
            put("go", t.go_example.as_bytes());
            put("input", t.input.as_bytes());
            put("spq", t.spq.as_bytes());
            for f in &t.flags {
                put("flag", f.as_bytes());
            }
            if !t.command.is_empty() {
                for (name, data) in &c.file.inputs {
                    put("file", name.as_bytes());
                    put("data", data.as_bytes());
                }
            }
        }
    }
    let digest = h.finalize();
    digest.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    // Go's TestArgs in mdtest/spqflags.
    #[test]
    fn args() {
        let supported = "-dynamic, -S, -j, -J, -f=csv, -f=line, -f=tsv, -superfused";
        type Case<'a> = (&'a [&'a str], Result<&'a [&'a str], String>);
        let cases: Vec<Case> = vec![
            (&[], Ok(&["-static", "-s"])),
            (&["-dynamic"], Ok(&["-dynamic", "-s"])),
            (&["-superfused"], Ok(&["-static", "-s", "-superfused"])),
            (
                &["-superfused", "-S", "-dynamic"],
                Ok(&["-dynamic", "-S", "-superfused"]),
            ),
            (&["-f=csv"], Ok(&["-static", "-f=csv"])),
            (&["-J"], Ok(&["-static", "-J"])),
            (
                &["-superfused", "-f=csv"],
                Ok(&["-static", "-f=csv", "-superfused"]),
            ),
            (
                &["-static"],
                Err(r#"flag "-static" is the default and should be omitted"#.into()),
            ),
            (
                &["-s"],
                Err(r#"flag "-s" is the default and should be omitted"#.into()),
            ),
            (
                &["-S", "-J"],
                Err(
                    r#"flags "-S" and "-J" cannot both be given (each sets the output format)"#
                        .into(),
                ),
            ),
            (
                &["-dynamic", "-dynamic"],
                Err(r#"flags "-dynamic" and "-dynamic" cannot both be given (each sets the type checking)"#.into()),
            ),
            (
                &["-o=out.sup"],
                Err(format!(
                    r#"unsupported flag "-o=out.sup" (supported flags are {supported})"#
                )),
            ),
            (
                &["-f", "csv"],
                Err(format!(
                    r#"unsupported flag "-f" (supported flags are {supported})"#
                )),
            ),
        ];
        for (flags, want) in cases {
            assert_eq!(spq_args(&s(flags)), want.map(s), "flags {flags:?}");
        }
    }

    fn cmd(command: &str, dir: &str, expected: &str, line: usize) -> Test {
        Test {
            command: command.into(),
            dir: dir.into(),
            expected: expected.into(),
            line,
            ..Test::default()
        }
    }

    fn spq(fails: bool, flags: &[&str]) -> Test {
        Test {
            expected: "expected\n".into(),
            fails,
            line: 2,
            input: "input\n".into(),
            spq: "spq\n".into(),
            flags: s(flags),
            ..Test::default()
        }
    }

    // Go's TestParseMarkdown.
    #[test]
    fn parse() {
        let spq_body = "#\nspq\n#\ninput\n#\nexpected\n~~~\n";
        type Want = Result<(Vec<(&'static str, &'static str)>, Vec<Test>), String>;
        let cases: Vec<(&str, String, Want)> = vec![
            (
                "mdtest-input",
                "\n~~~mdtest-input filename\n1234\n~~~\n".into(),
                Ok((vec![("filename", "1234\n")], vec![])),
            ),
            (
                "mdtest-input without file name",
                "\n~~~mdtest-input\n1234\n~~~\n".into(),
                Err("mdtest-input without file name".into()),
            ),
            (
                "mdtest-input with duplicate file name",
                "\n~~~mdtest-input f\n1234\n~~~\n~~~mdtest-input f\n1234\n~~~\n".into(),
                Err("mdtest-input with duplicate file name".into()),
            ),
            (
                "mdtest-command only",
                "\n~~~mdtest-command only\n1234\n~~~\n~~~\nother code block\n~~~\n".into(),
                Err("line 2: unpaired mdtest-command".into()),
            ),
            (
                "mdtest-output only",
                "\n~~~mdtest-output only\n1234\n~~~\n~~~\nother code block\n~~~\n".into(),
                Err("line 2: unpaired mdtest-output".into()),
            ),
            (
                "mdtest-command with unknown word",
                "\n~~~mdtest-command unknown\nblock 1\n~~~\n~~~mdtest-output\nblock 2\n~~~\n"
                    .into(),
                Err(r#"line 2: unknown word in mdtest-command info string: "unknown""#.into()),
            ),
            (
                "two commands",
                "\n~~~mdtest-command 1\nblock 1\n~~~\n~~~mdtest-command 2\nblock 2\n~~~\n~~~mdtest-output 2\nblock 3\n~~~\n".into(),
                Err("line 2: unpaired mdtest-command".into()),
            ),
            (
                "mdtest-command with dir and fails",
                "\n~~~mdtest-command dir=d fails\nblock 1\n~~~\n~~~mdtest-output\nblock 2\n~~~\n"
                    .into(),
                Ok((
                    vec![],
                    vec![Test {
                        fails: true,
                        ..cmd("block 1\n", "d", "block 2\n", 2)
                    }],
                )),
            ),
            (
                "two tests",
                "\n~~~mdtest-command dir=1\nblock 1\n~~~\n~~~mdtest-output\nblock 2\n~~~\n~~~mdtest-command dir=2\nblock 3\n~~~\n~~~mdtest-output\nblock 4\n~~~\n".into(),
                Ok((
                    vec![],
                    vec![
                        cmd("block 1\n", "1", "block 2\n", 2),
                        cmd("block 3\n", "2", "block 4\n", 8),
                    ],
                )),
            ),
            (
                "headed output",
                "\n~~~mdtest-command\nblock 1\n~~~\n~~~mdtest-output head\nblock 2\n...\n~~~\n"
                    .into(),
                Ok((
                    vec![],
                    vec![Test {
                        head: true,
                        ..cmd("block 1\n", "", "block 2\n", 2)
                    }],
                )),
            ),
            (
                "non-headed output with trailing ellipsis",
                "\n~~~mdtest-command\nblock 1\n~~~\n~~~mdtest-output\nblock 2\n...\n~~~\n".into(),
                Ok((vec![], vec![cmd("block 1\n", "", "block 2\n...\n", 2)])),
            ),
            (
                "mdtest-spq",
                "\n~~~mdtest-spq\n# Multiple '#' lines are allowed.\n#\nspq\n#\ninput\n#\nexpected\n~~~\n".into(),
                Ok((vec![], vec![spq(false, &[])])),
            ),
            (
                "mdtest-spq with fails",
                "\n~~~mdtest-spq fails\n# Multiple '#' lines are allowed.\n#\nspq\n#\ninput\n#\nexpected\n~~~\n".into(),
                Ok((vec![], vec![spq(true, &[])])),
            ),
            (
                "mdtest-spq with flags",
                format!("\n~~~mdtest-spq fails -dynamic {{data-layout=\"stacked\"}} -superfused\n{spq_body}"),
                Ok((vec![], vec![spq(true, &["-dynamic", "-superfused"])])),
            ),
            (
                "mdtest-spq with flags separated by commas and tabs",
                format!("\n~~~mdtest-spq fails,-dynamic\t-superfused\n{spq_body}"),
                Ok((vec![], vec![spq(true, &["-dynamic", "-superfused"])])),
            ),
            (
                "mdtest-spq with default flag",
                format!("\n~~~mdtest-spq -static\n{spq_body}"),
                Err(r#"line 2: mdtest-spq flag "-static" is the default and should be omitted"#.into()),
            ),
            (
                "mdtest-spq with unsupported flag",
                format!("\n~~~mdtest-spq -o=out.sup\n{spq_body}"),
                Err(r#"line 2: mdtest-spq unsupported flag "-o=out.sup" (supported flags are -dynamic, -S, -j, -J, -f=csv, -f=line, -f=tsv, -superfused)"#.into()),
            ),
            (
                "mdtest-spq with leading garbage",
                "\n~~~mdtest-spq\ngarbage\n#\nspq\n#\ninput\n#\nexpected\n~~~\n\t".into(),
                Err("line 2: mdtest-spq content must begin with '#'".into()),
            ),
            (
                "mdtest-spq with too many sections",
                "\n~~~mdtest-spq\n#\nspq\n#\ninput\n#\nexpected\n#\nextra\n~~~\n\t".into(),
                Err("line 2: mdtest-spq content has 4 '#'-prefixed sections (expected 3)".into()),
            ),
            (
                "mdtest-spq with too few sections",
                "\n~~~mdtest-spq\n#\nspq\n#\ninput\n~~~\n\t".into(),
                Err("line 2: mdtest-spq content has 2 '#'-prefixed sections (expected 3)".into()),
            ),
            // Not in Go's tests: blocks nested in lists keep their line
            // and lose the list's indentation, as with goldmark.
            (
                "nested in a list",
                "* item\n\n  ```mdtest-spq\n  #\n  spq\n  #\n  input\n  #\n  expected\n  ```\n"
                    .into(),
                Ok((
                    vec![],
                    vec![Test {
                        line: 3,
                        ..spq(false, &[])
                    }],
                )),
            ),
        ];
        for (name, md, want) in cases {
            let got = parse_markdown(&md);
            let want = want.map(|(inputs, tests)| {
                (
                    inputs
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect::<BTreeMap<_, _>>(),
                    tests,
                )
            });
            assert_eq!(got, want, "{name}");
        }
    }

    #[test]
    fn output() {
        let t = |expected: &str, head: bool, fails: bool| Test {
            expected: expected.into(),
            head,
            fails,
            ..Test::default()
        };
        assert_eq!(
            check_output(&t("a\n", false, false), b"a\n", None, false),
            Ok(())
        );
        assert_eq!(
            check_output(&t("a\n", true, false), b"a\nb\n", None, false),
            Ok(())
        );
        assert!(check_output(&t("a\n", false, false), b"a\nb\n", None, false).is_err());
        assert_eq!(
            check_output(
                &t("", false, false),
                b"oops\n",
                Some("exit status 1".into()),
                false
            ),
            Err("exit status 1\noutput:\noops\n".into())
        );
        assert_eq!(
            check_output(
                &t("oops\n", false, true),
                b"oops\n",
                Some("exit status 1".into()),
                false
            ),
            Ok(())
        );
        assert_eq!(
            check_output(&t("", false, true), b"", None, false),
            Err("command succeeded unexpectedly".into())
        );
        // A timeout isn't the failure a `fails` test expects.
        assert!(check_output(&t("", false, true), b"", Some("timed out".into()), true).is_err());
    }
}

#[cfg(test)]
mod list_tests {
    use super::*;

    fn set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    fn map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(i, r)| (i.to_string(), r.to_string()))
            .collect()
    }

    #[test]
    fn check() {
        let e = Expected::new(
            set(&["p:1"]),
            map(&[("s:1", "a divergence"), ("s:2", "another")]),
            map(&[("q:1", "robot-http: robot scans"), ("q:2", "const-eval: x")]),
        )
        .unwrap();
        let all: BTreeSet<&str> = ["p:1", "s:1", "s:2", "q:1", "q:2", "n:1", "n:2"].into();
        // As the lists say: nothing to report.
        let ok = [
            ("p:1", true),
            ("s:1", false),
            ("s:2", false),
            ("q:1", false),
            ("q:2", false),
            ("n:1", true),
        ];
        assert_eq!(e.check(&ok, &all, false), Vec::<String>::new());
        // A failure on no list, a skip entry that passes, and a stale
        // pending entry.
        let bad = [("n:2", false), ("s:1", true), ("q:1", true)];
        let got = e.check(&bad, &all, true);
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(
            got[0].starts_with("n:2: fails and is on no list"),
            "{got:?}"
        );
        assert!(
            got[1].starts_with("s:1: passes but is on the skip list"),
            "{got:?}"
        );
        assert!(
            got[2].starts_with("q:1: passes but is on the pending list (robot-http"),
            "{got:?}"
        );
        // Entries that aren't examples, unless filters chose the run.
        let fewer: BTreeSet<&str> = ["p:1", "s:1", "q:1"].into();
        assert_eq!(
            e.check(&[], &fewer, false),
            vec![
                "s:2: on the skip list but not an example".to_string(),
                "q:2: on the pending list but not an example".to_string(),
            ]
        );
        assert!(e.check(&[], &fewer, true).is_empty());
        // A pass-listed failure is the pass list's to report.
        assert!(e.check(&[("p:1", false)], &all, true).is_empty());
    }

    #[test]
    fn lists() {
        let r = |id: &str| map(&[(id, "o: r")]);
        assert!(Expected::new(set(&["a"]), r("a"), BTreeMap::new()).is_err());
        assert!(Expected::new(set(&["a"]), BTreeMap::new(), r("a")).is_err());
        assert!(Expected::new(set(&[]), r("a"), r("a")).is_err());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending");
        fs::write(
            &path,
            "# header\na:1 # robot-http: why\nb:2 # const-eval: why\n",
        )
        .unwrap();
        assert_eq!(read_pending_list(&path).unwrap().len(), 2);
        remove_from_list(&path, &["a:1"].into()).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# header\nb:2 # const-eval: why\n"
        );
        fs::write(&path, "a:1 # no owner here\n").unwrap();
        assert!(read_pending_list(&path).is_err());
    }

    /// An edit that moves a book example's lines changes its id, so
    /// `--update` takes skip and pending entries for ids that are gone.
    #[test]
    fn removes_stale_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skip");
        fs::write(&path, "# header\na.md:3 # why\nb.md:5 # why\n").unwrap();
        let stale = remove_stale(&path, &["a.md:4", "b.md:5"].into()).unwrap();
        assert_eq!(stale, ["a.md:3"]);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# header\nb.md:5 # why\n"
        );
        assert!(
            remove_stale(&dir.path().join("none"), &BTreeSet::new())
                .unwrap()
                .is_empty()
        );
    }
}

#[cfg(test)]
mod run_tests {
    use super::*;

    /// The runner itself can fail: a command whose output differs from
    /// what its block expects, or whose exit status is wrong, fails, and
    /// tests in one file share its inputs and directory.
    #[test]
    fn runs_commands() {
        let md = "\
```mdtest-input in.txt
hello
```
```mdtest-command
cat in.txt; echo made > made.txt
```
```mdtest-output
hello
```
```mdtest-command
cat made.txt; echo $HOME
```
```mdtest-output
made
DIR
```
```mdtest-command
echo out; echo err >&2; exit 3
```
```mdtest-output
out
err
```
```mdtest-command fails
echo out; echo err >&2; exit 3
```
```mdtest-output
out
err
```
```mdtest-command
echo bye
```
```mdtest-output
hello
```
";
        let (inputs, tests) = parse_markdown(md).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        for (name, content) in &inputs {
            fs::write(tmp.path().join(name), content).unwrap();
        }
        let cfg = Config {
            root: tmp.path().to_path_buf(),
            go_tree: None,
            super_bin: "super".into(),
            path: std::env::var("PATH").unwrap(),
            jobs: 1,
            timeout: Duration::from_secs(60),
        };
        let mut tests = tests;
        tests[1].expected = tests[1]
            .expected
            .replace("DIR", &tmp.path().display().to_string());
        let res: Vec<_> = tests
            .iter()
            .map(|t| run_test(t, tmp.path(), &cfg))
            .collect();
        assert_eq!(res[0], Ok(()));
        assert_eq!(res[1], Ok(()));
        assert_eq!(res[2], Err("exit status 3\noutput:\nout\nerr\n".into()));
        assert_eq!(res[3], Ok(()));
        let e = res[4].clone().unwrap_err();
        assert!(e.starts_with("expected and actual output differ:"), "{e}");
        assert!(e.contains("-hello\n+bye\n"), "{e}");
    }

    /// Only book/ is searched, so the repository's other Markdown files
    /// aren't examples, and ids are relative to the root.
    #[test]
    fn loads_only_the_book() {
        let tmp = tempfile::tempdir().unwrap();
        let example = "```mdtest-command\necho hi\n```\n```mdtest-output\nhi\n```\n";
        for dir in ["book/src", "ztests", "target/doc"] {
            fs::create_dir_all(tmp.path().join(dir)).unwrap();
            fs::write(tmp.path().join(dir).join("a.md"), example).unwrap();
        }
        fs::write(tmp.path().join("README.md"), example).unwrap();
        let files = load(tmp.path()).unwrap();
        let rels: Vec<&str> = files.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(rels, ["book/src/a.md"]);
    }

    /// Without a Go tree to vet in, a Go example isn't run (and doesn't
    /// fail), and the file's other examples still run.
    #[test]
    fn go_examples_need_a_go_tree() {
        let src = "```mdtest-go-example\npackage main\n```\n\
                   ```mdtest-command\necho hi\n```\n```mdtest-output\nhi\n```\n";
        let (inputs, tests) = parse_markdown(src).unwrap();
        let file = File {
            rel: "book/a.md".into(),
            inputs,
            tests: Ok(tests),
        };
        let files = [file];
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config {
            root: tmp.path().to_path_buf(),
            go_tree: None,
            super_bin: "super".into(),
            path: std::env::var("PATH").unwrap(),
            jobs: 1,
            timeout: Duration::from_secs(60),
        };
        let outcomes = run_all(&cases(&files, &|_| true), &cfg, &|| {});
        assert_eq!(
            outcomes,
            [Outcome::Unavailable(GO_UNAVAILABLE.into()), Outcome::Pass]
        );
    }
}
