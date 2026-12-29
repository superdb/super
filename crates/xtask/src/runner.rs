//! Finding, selecting and running the ztests of a super tree, and the
//! pass and skip lists.
//!
//! Discovery follows Go's `findZTests` and `ztest.Load` in super's
//! `spq_test.go` and `ztest/ztest.go`: every `*.yaml` file whose path
//! relative to the root matches `.*ztests/.*\.yaml$`, skipping hidden
//! directories.  Go names each test `<file>/<line>`; this runner names it
//! by a stable id instead (see [`Case::id`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use crate::ztest::{self, Failure, SpqRunner, Style, ZTest};

/// One test: a document in a ztest YAML file, or a file that failed to
/// load (which Go reports as one failing test).
#[derive(Debug)]
pub struct Case {
    /// The stable test id: the YAML file's path relative to the super
    /// root (with `/` separators), followed by `/<n>`, the 1-based index
    /// of the document, when the file holds several tests.
    pub id: String,
    /// The YAML file's path relative to the root.
    pub rel: String,
    pub path: PathBuf,
    /// The 0-based index of the test's document in the file.
    pub index: usize,
    pub test: Result<ZTest, String>,
}

impl Case {
    /// The report group: the path up to and including its first
    /// `ztests` directory, e.g. `runtime/ztests`.
    pub fn group(&self) -> &str {
        group_of(&self.rel)
    }
}

pub fn group_of(rel: &str) -> &str {
    let mut end = 0;
    for comp in rel.split('/') {
        end += comp.len();
        if comp == "ztests" {
            return &rel[..end];
        }
        end += 1;
    }
    rel.rsplit_once('/').map_or("", |(d, _)| d)
}

/// Finds the ztest YAML files under `root`, sorted by relative path.
pub fn find_ztest_files(root: &Path) -> io::Result<Vec<String>> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // symlink_metadata, like Go's filepath.Walk: links aren't
            // followed.
            let ft = entry.file_type()?;
            if ft.is_dir() {
                // Skip hidden directories (e.g., .git and .worktrees).
                if !name.starts_with('.') {
                    walk(root, &entry.path(), out)?;
                }
            } else if name.ends_with(".yaml") {
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .expect("under root")
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/");
                // Go's pattern .*ztests/.*\.yaml$.
                if rel.contains("ztests/") {
                    out.push(rel);
                }
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(root, root, &mut out)?;
    out.sort();
    Ok(out)
}

/// Loads the tests under `root` whose ids match any of `filters` (see
/// [`matches_filter`]), or every test if there are no filters.  It reads
/// only the files that could hold a matching test.
pub fn load(root: &Path, filters: &[String]) -> io::Result<Vec<Case>> {
    let mut cases = Vec::new();
    for rel in find_ztest_files(root)? {
        if !filters.is_empty() && !filters.iter().any(|f| may_match_file(f, &rel)) {
            continue;
        }
        let path = root.join(&rel);
        match ztest::from_yaml_file(&path) {
            Err(e) => cases.push(Case {
                id: rel.clone(),
                rel,
                path,
                index: 0,
                test: Err(e),
            }),
            Ok(zs) => {
                let several = zs.len() > 1;
                for (i, z) in zs.into_iter().enumerate() {
                    let id = if several {
                        format!("{}/{}", rel, i + 1)
                    } else {
                        rel.clone()
                    };
                    cases.push(Case {
                        id,
                        rel: rel.clone(),
                        path: path.clone(),
                        index: i,
                        test: Ok(z),
                    });
                }
            }
        }
    }
    if !filters.is_empty() {
        cases.retain(|c| filters.iter().any(|f| matches_filter(f, &c.id)));
    }
    Ok(cases)
}

/// A test filter: a glob if it contains `*` or `?` (where `*` also
/// matches `/`), matched against the whole id, or else a substring of
/// the id.  One that ends in a test's number (`x.yaml/1`) matches only that
/// test, and not `x.yaml/12`.
pub fn matches_filter(filter: &str, id: &str) -> bool {
    let number = filter.rsplit_once(".yaml/").map_or("", |(_, n)| n);
    if filter.contains(['*', '?']) {
        glob_match(filter.as_bytes(), id.as_bytes())
    } else if !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) {
        id.ends_with(filter)
    } else {
        id.contains(filter)
    }
}

/// Whether `filter` could match a test in the file `rel`, whose id is
/// `rel`, or `rel/<n>` if the file holds several tests.
fn may_match_file(filter: &str, rel: &str) -> bool {
    let glob = if filter.contains(['*', '?']) {
        filter.to_string()
    } else {
        format!("*{filter}*")
    };
    // If the glob matches `rel/<n>`, some prefix of it matches `rel`, and
    // the rest holds only characters that can match in `/<n>`.
    let min = glob
        .trim_end_matches(|c: char| c.is_ascii_digit() || "/?*".contains(c))
        .len();
    (min..=glob.len()).any(|i| glob_match(&glob.as_bytes()[..i], rel.as_bytes()))
}

fn glob_match(p: &[u8], s: &[u8]) -> bool {
    // Iterative wildcard matching with backtracking to the last '*'.
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, si));
            pi += 1;
        } else if let Some((sp, ss)) = star {
            pi = sp + 1;
            si = ss + 1;
            star = Some((sp, ss + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

/// The outcome of one test.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Pass,
    Fail(String),
    /// Skipped by the test's own `skip` or `tag` field.
    Skip(String),
    /// Skipped by the skip list.
    SkipListed(String),
    /// Not run because a tool it needs isn't here (rustfs for the S3
    /// tests; see [`crate::s3`]).  A pass-listed test may be unavailable.
    Unavailable(String),
}

/// How to run tests.
pub struct Config<'a> {
    pub spq: &'a dyn SpqRunner,
    /// Directories put first on `PATH` for script tests (Go's
    /// `ZTEST_PATH`), `:`-separated.
    pub script_path: String,
    pub jobs: usize,
    pub timeout: Duration,
    /// The value of `ZTEST_TAG`.
    pub ztest_tag: String,
    /// Why script tests can't run, if they can't (on the Rust runtime,
    /// until there's a Rust `super` command).  They fail with this.
    pub no_scripts: Option<String>,
    /// What tests that use Go's `s3.sh` run with (see [`crate::s3`]), or
    /// `None` if there's no rustfs, so they can't run.
    pub s3: Option<&'a crate::s3::Tools>,
}

/// Runs one test (Go's `ZTest.Run`, without the skip check).
pub fn run_case(case: &Case, cfg: &Config) -> Outcome {
    try_case(case, cfg).unwrap_or_else(|e| Outcome::Fail(e.msg))
}

fn try_case(case: &Case, cfg: &Config) -> Result<Outcome, Failure> {
    let z = match &case.test {
        Err(e) => return Err(format!("{}: {}", case.rel, e).into()),
        Ok(z) => z,
    };
    if let Some(reason) = z.should_skip(&cfg.ztest_tag) {
        return Ok(Outcome::Skip(reason));
    }
    let res = match z.style() {
        Style::Spq => z.run_spq(cfg.spq, cfg.timeout),
        Style::Script if cfg.no_scripts.is_some() => Err(cfg.no_scripts.clone().unwrap().into()),
        Style::Script => {
            let (path, replace) = if crate::s3::needs_s3(z) {
                match cfg.s3 {
                    Some(t) => (
                        format!("{}:{}", t.path(), cfg.script_path),
                        vec![("s3.sh", t.s3_sh())],
                    ),
                    None => return Ok(Outcome::Unavailable(crate::s3::UNAVAILABLE.into())),
                }
            } else {
                (cfg.script_path.clone(), vec![])
            };
            match crate::cleanup::TempDir::new("ztest") {
                Err(e) => Err(e.to_string().into()),
                Ok(tmp) => {
                    let test_dir = case.path.parent().expect("file has a parent");
                    z.run_script_replacing(&path, test_dir, tmp.path(), cfg.timeout, &replace)
                }
            }
        }
    };
    match res {
        Ok(()) => Ok(Outcome::Pass),
        // Lead with the file and line so errors are navigable in editors.
        Err(e) => Err(Failure {
            msg: format!("{}:{}: {}", case.path.display(), z.line, e.msg),
            actual: e.actual,
        }),
    }
}

/// Runs `cases` and, in the files of those whose output isn't what they
/// expect, makes it what they expect.  Returns the ids of the ones it
/// changed, and why it couldn't change others.
pub fn update_outputs(
    cases: &[&Case],
    skip: &BTreeMap<String, String>,
    cfg: &Config,
) -> io::Result<(Vec<String>, Vec<String>)> {
    let actual = parallel(cases, cfg.jobs, |case| {
        if skip.contains_key(&case.id) {
            return None;
        }
        try_case(case, cfg).err()?.actual
    });
    // What a killed test put out isn't what it should.
    if crate::cleanup::interrupted().is_some() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let mut files: BTreeMap<&Path, Vec<(&Case, ZTest)>> = BTreeMap::new();
    for (case, z) in cases.iter().zip(actual) {
        if let Some(z) = z {
            files.entry(&case.path).or_default().push((case, *z));
        }
    }
    let (mut changed, mut refused) = (Vec::new(), Vec::new());
    for (path, tests) in files {
        let text = fs::read_to_string(path)?;
        let actual = tests.iter().map(|(c, z)| (c.index, z.clone())).collect();
        let new = ztest::update::update(&text, &actual)
            .map_err(|e| io::Error::other(format!("{}: {e}", path.display())))?;
        if new.text != text {
            fs::write(path, new.text)?;
        }
        for (c, _) in &tests {
            match new.refused.get(&c.index) {
                None => changed.push(c.id.clone()),
                Some(why) => refused.push(format!("{}: {why}", c.id)),
            }
        }
    }
    Ok((changed, refused))
}

/// Runs `cases` on `cfg.jobs` threads, except those in `skip`, and
/// returns their outcomes in order.  `progress` is called after each
/// test finishes.
pub fn run_all(
    cases: &[&Case],
    skip: &BTreeMap<String, String>,
    cfg: &Config,
    progress: &(dyn Fn(&Case, &Outcome) + Sync),
) -> Vec<Outcome> {
    parallel(cases, cfg.jobs, |case| {
        let outcome = match skip.get(&case.id) {
            Some(reason) => Outcome::SkipListed(reason.clone()),
            None => run_case(case, cfg),
        };
        progress(case, &outcome);
        outcome
    })
}

/// What `f` returns for each of `cases`, called on `jobs` threads.
fn parallel<T: Send>(cases: &[&Case], jobs: usize, f: impl Fn(&Case) -> T + Sync) -> Vec<T> {
    let next = AtomicUsize::new(0);
    let results: Vec<Mutex<Option<T>>> = cases.iter().map(|_| Mutex::new(None)).collect();
    thread::scope(|s| {
        for _ in 0..jobs.max(1) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(case) = cases.get(i) else { break };
                    let result = f(case);
                    *results[i].lock().unwrap() = Some(result);
                }
            });
        }
    });
    results
        .into_iter()
        .map(|m| m.into_inner().unwrap().expect("every case ran"))
        .collect()
}

/// The pass list: the tests the port passes, one per line as
///
/// ```text
/// <test id>  <hash>
/// ```
///
/// where the hash is [`test_hash`] of the test when it was last seen
/// passing.  The hash ties an entry to the test's content, since a pin
/// bump can change a test or move another test to its id.  Comment lines
/// (starting with `#`) and blank lines are kept as they are.
#[derive(Debug, Clone, PartialEq)]
pub struct PassList {
    lines: Vec<PassLine>,
}

#[derive(Debug, Clone, PartialEq)]
enum PassLine {
    Text(String),
    Entry { id: String, hash: String },
}

/// What [`PassList::set`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum SetResult {
    Added,
    Refreshed,
    Unchanged,
}

const PASS_LIST_HEADER: &str = "\
# Ztests the Rust port passes, one per line as <test id>  <hash>, where
# the hash is of the test's content when it last passed.
# `cargo xtask ztest --check` fails if any of them fails, is skipped, or
# has changed, and `cargo xtask ztest --update` adds tests that newly
# pass and refreshes the hashes of changed tests that pass.
";

impl PassList {
    /// Reads a pass list.  A missing file is an empty list with the
    /// standard header.
    pub fn read(path: &Path) -> Result<PassList, String> {
        match fs::read_to_string(path) {
            Ok(text) => PassList::parse(&text).map_err(|e| format!("{}:{}", path.display(), e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Ok(PassList::parse(PASS_LIST_HEADER).expect("header parses"))
            }
            Err(e) => Err(format!("{}: {}", path.display(), e)),
        }
    }

    pub fn parse(text: &str) -> Result<PassList, String> {
        let mut lines = Vec::new();
        let mut seen = BTreeSet::new();
        for (n, line) in text.lines().enumerate() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                lines.push(PassLine::Text(line.to_string()));
                continue;
            }
            let fields: Vec<&str> = t.split_whitespace().collect();
            let [id, hash] = fields[..] else {
                return Err(format!("{}: want <test id> <hash>", n + 1));
            };
            if !is_hash(hash) {
                return Err(format!("{}: malformed hash {hash:?}", n + 1));
            }
            if !seen.insert(id.to_string()) {
                return Err(format!("{}: duplicate id {id}", n + 1));
            }
            lines.push(PassLine::Entry {
                id: id.to_string(),
                hash: hash.to_string(),
            });
        }
        Ok(PassList { lines })
    }

    fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.lines.iter().filter_map(|l| match l {
            PassLine::Entry { id, hash } => Some((id.as_str(), hash.as_str())),
            PassLine::Text(_) => None,
        })
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.entries().map(|(id, _)| id)
    }

    /// The hash recorded for `id`, if it's on the list.
    pub fn hash(&self, id: &str) -> Option<&str> {
        self.entries().find(|(i, _)| *i == id).map(|(_, h)| h)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.hash(id).is_some()
    }

    /// Records that `id` passes with content hash `hash`.  A new entry
    /// goes before the first entry whose id sorts after it, so a sorted
    /// list stays sorted.
    pub fn set(&mut self, id: &str, hash: &str) -> SetResult {
        for line in &mut self.lines {
            if let PassLine::Entry { id: i, hash: h } = line
                && i == id
            {
                if h == hash {
                    return SetResult::Unchanged;
                }
                *h = hash.to_string();
                return SetResult::Refreshed;
            }
        }
        let entry = PassLine::Entry {
            id: id.to_string(),
            hash: hash.to_string(),
        };
        let at = self
            .lines
            .iter()
            .position(|l| matches!(l, PassLine::Entry { id: i, .. } if i.as_str() > id))
            .unwrap_or(self.lines.len());
        self.lines.insert(at, entry);
        SetResult::Added
    }

    /// Removes the entries whose ids fail `keep`, and returns their ids.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) -> Vec<String> {
        let mut removed = Vec::new();
        self.lines.retain(|line| match line {
            PassLine::Entry { id, .. } if !keep(id) => {
                removed.push(id.clone());
                false
            }
            _ => true,
        });
        removed
    }

    pub fn to_text(&self) -> String {
        let mut s = String::new();
        for line in &self.lines {
            match line {
                PassLine::Text(t) => s.push_str(t),
                PassLine::Entry { id, hash } => {
                    s.push_str(id);
                    s.push_str("  ");
                    s.push_str(hash);
                }
            }
            s.push('\n');
        }
        s
    }

    pub fn write(&self, path: &Path) -> io::Result<()> {
        fs::write(path, self.to_text())
    }
}

const HASH_LEN: usize = 8;

fn is_hash(s: &str) -> bool {
    s.len() == HASH_LEN
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A short hash of what a test does and expects: its query or script,
/// flags, environment, inputs and expected outputs, including the files
/// in the test's directory that they name.  Not its `skip` or `tag`,
/// which `--check` handles separately.  `None` for a file that didn't
/// load.
pub fn test_hash(case: &Case) -> Option<String> {
    use sha2::{Digest, Sha256};
    let z = case.test.as_ref().ok()?;
    let dir = case.path.parent()?;
    let mut h = Sha256::new();
    let mut put = |name: &str, b: Option<&[u8]>| {
        h.update(name.as_bytes());
        match b {
            None => h.update([0]),
            Some(b) => {
                h.update([1]);
                h.update((b.len() as u64).to_le_bytes());
                h.update(b);
            }
        }
    };
    put("spq", Some(z.spq.as_bytes()));
    put("flags", Some(z.flags.as_bytes()));
    put("input", z.input.as_deref());
    put("output", Some(&z.output));
    put("error", Some(z.error.as_bytes()));
    put("script", Some(z.script.as_bytes()));
    for name in z.env.iter().flatten() {
        put("env", Some(name.as_bytes()));
    }
    for (kind, files) in [("inputs", &z.inputs), ("outputs", &z.outputs)] {
        put(kind, files.as_ref().map(|_| &b""[..]));
        for f in files.iter().flatten() {
            put("name", Some(f.name.as_bytes()));
            put("data", f.data.as_deref());
            put("source", Some(f.source.as_bytes()));
            put("regexp", Some(f.re.as_bytes()));
            if f.data.is_none() && f.re.is_empty() {
                let path = dir.join(if f.source.is_empty() {
                    &f.name
                } else {
                    &f.source
                });
                put("file", fs::read(path).ok().as_deref());
            }
        }
    }
    let digest = h.finalize();
    Some(
        digest
            .iter()
            .take(HASH_LEN / 2)
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

/// Reads a skip list: lines of the form `<id> # <reason>`, where white
/// space precedes the `#`.  Every entry needs a reason.  Blank lines and lines starting with `#` are ignored.
pub fn read_skip_list(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{}: {}", path.display(), e)),
    };
    let mut skips = BTreeMap::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let err = |msg: &str| format!("{}:{}: {}", path.display(), n + 1, msg);
        // The reason follows the first '#' preceded by white space, so an
        // id may contain '#'.
        let split = line
            .char_indices()
            .find(|&(i, c)| c == '#' && line[..i].ends_with(char::is_whitespace));
        let Some((id, reason)) = split.map(|(i, _)| (&line[..i], &line[i + 1..])) else {
            return Err(err(
                "a skip list entry needs a reason after white space and #",
            ));
        };
        let (id, reason) = (id.trim(), reason.trim());
        if id.is_empty() || id.contains(char::is_whitespace) {
            return Err(err("malformed test id"));
        }
        if reason.is_empty() {
            return Err(err("a skip list entry needs a reason after #"));
        }
        if skips.insert(id.to_string(), reason.to_string()).is_some() {
            return Err(err(&format!("duplicate id {id}")));
        }
    }
    Ok(skips)
}

/// Pass counts by report group: group → (passed, total).
pub fn report(cases: &[&Case], outcomes: &[Outcome]) -> BTreeMap<String, (usize, usize)> {
    let mut groups: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (case, outcome) in cases.iter().zip(outcomes) {
        let g = groups.entry(case.group().to_string()).or_default();
        g.1 += 1;
        if *outcome == Outcome::Pass {
            g.0 += 1;
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups() {
        assert_eq!(group_of("runtime/ztests/op/x.yaml"), "runtime/ztests");
        assert_eq!(group_of("ztests/x.yaml"), "ztests");
        assert_eq!(group_of("a/b/ztests/x.yaml"), "a/b/ztests");
        assert_eq!(group_of("myztests/x.yaml"), "myztests");
        assert_eq!(group_of("a/myztests/x.yaml"), "a/myztests");
    }

    #[test]
    fn filters() {
        assert!(matches_filter("op/sort", "runtime/ztests/op/sort.yaml"));
        assert!(!matches_filter("op/sorts", "runtime/ztests/op/sort.yaml"));
        assert!(matches_filter(
            "runtime/*/sort.yaml",
            "runtime/ztests/op/sort.yaml"
        ));
        assert!(matches_filter("*.yaml/?", "a/ztests/b.yaml/2"));
        assert!(!matches_filter("*.yaml/?", "a/ztests/b.yaml/12"));
        assert!(!matches_filter("runtime/*", "sio/ztests/runtime/x.yaml"));
        assert!(matches_filter("b.yaml/1", "a/ztests/b.yaml/1"));
        assert!(!matches_filter("b.yaml/1", "a/ztests/b.yaml/12"));
        assert!(matches_filter("b.yaml/", "a/ztests/b.yaml/12"));
    }

    #[test]
    fn filters_on_files() {
        let rel = "a/ztests/b1.yaml";
        // A file is read if a filter matches any id it could hold.
        for filter in [
            "",
            "b1",
            "b1.yaml",
            "b1.yaml/",
            "b1.yaml/12",
            "/1",
            "2",
            "*",
            "*b1*",
            "a/*",
            "*.yaml",
            "*.yaml/?",
            "*.yaml/*",
            "*.yaml?12",
            "*12",
            "*b*2",
            "a/ztests/b1.yaml/1?",
        ] {
            let ids = [rel.to_string(), format!("{rel}/1"), format!("{rel}/12")];
            assert!(ids.iter().any(|id| matches_filter(filter, id)), "{filter}");
            assert!(may_match_file(filter, rel), "{filter}");
        }
        for filter in [
            "b2",
            "ztests/b1/",
            "a/ztests/1",
            "b.yaml/1",
            "b1.yaml/x",
            "b/*",
            "*/b?",
            "*.yaml/x*",
        ] {
            assert!(!may_match_file(filter, rel), "{filter}");
        }
    }

    #[test]
    fn load_reads_only_matching_files() {
        let dir = tempfile::tempdir().unwrap();
        let ztests = dir.path().join("ztests");
        fs::create_dir(&ztests).unwrap();
        let test = "spq: values 1\noutput: |\n  1\n";
        fs::write(ztests.join("one.yaml"), test).unwrap();
        fs::write(ztests.join("two.yaml"), format!("{test}---\n{test}")).unwrap();
        // A file that doesn't load becomes a failing test, so it shows
        // whether the file was read.
        fs::write(ztests.join("bad.yaml"), "nonsense: 1\n").unwrap();
        let ids = |filters: &[&str]| -> Vec<String> {
            let filters: Vec<String> = filters.iter().map(|f| f.to_string()).collect();
            let cases = load(dir.path(), &filters).unwrap();
            cases.into_iter().map(|c| c.id).collect()
        };
        let all = [
            "ztests/bad.yaml",
            "ztests/one.yaml",
            "ztests/two.yaml/1",
            "ztests/two.yaml/2",
        ];
        assert_eq!(ids(&[]), all);
        assert_eq!(ids(&["one", "two.yaml/2"]), [all[1], all[3]]);
        assert_eq!(ids(&["*/?"]), [all[2], all[3]]);
        assert!(ids(&["three"]).is_empty());
    }

    #[test]
    fn skip_list() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("skip");
        fs::write(
            &p,
            "# header\n\na/ztests/x.yaml # flaky # really\na/ztests/x#y.yaml\t# odd name\n",
        )
        .unwrap();
        let skips = read_skip_list(&p).unwrap();
        assert_eq!(skips["a/ztests/x.yaml"], "flaky # really");
        assert_eq!(skips["a/ztests/x#y.yaml"], "odd name");
        for bad in [
            "a/ztests/x.yaml\n",
            "a/ztests/x.yaml #   \n",
            "a/ztests/x.yaml#reason\n",
        ] {
            fs::write(&p, bad).unwrap();
            assert!(read_skip_list(&p).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn pass_list_keeps_lines() {
        let text = "# header\n\nb  00000000\n# about d\nd  11111111\n";
        let mut pl = PassList::parse(text).unwrap();
        assert_eq!(pl.to_text(), text);
        assert_eq!(pl.hash("d"), Some("11111111"));
        assert_eq!(pl.set("d", "11111111"), SetResult::Unchanged);
        assert_eq!(pl.set("d", "22222222"), SetResult::Refreshed);
        assert_eq!(pl.set("a", "33333333"), SetResult::Added);
        assert_eq!(pl.set("c", "44444444"), SetResult::Added);
        assert_eq!(pl.set("e", "55555555"), SetResult::Added);
        assert_eq!(
            pl.to_text(),
            "# header\n\na  33333333\nb  00000000\n# about d\nc  44444444\nd  22222222\ne  55555555\n"
        );
        assert_eq!(PassList::parse(&pl.to_text()).unwrap(), pl);
        for bad in [
            "a\n",
            "a 1234567\n",
            "a 1234567g\n",
            "a 12345678 x\n",
            "a 12345678\na 12345678\n",
        ] {
            assert!(PassList::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn hash_tracks_content() {
        let dir = tempfile::tempdir().unwrap();
        let zdir = dir.path().join("ztests");
        fs::create_dir(&zdir).unwrap();
        let hash = |yaml: &str| {
            fs::write(zdir.join("t.yaml"), yaml).unwrap();
            let cases = load(dir.path(), &[]).unwrap();
            test_hash(&cases[0]).unwrap()
        };
        let base = hash("spq: a\ninput: x\noutput: y\n");
        assert!(is_hash(&base));
        assert_eq!(
            hash("# comment\nspq: a\ninput: x\noutput: y\nskip: later\n"),
            base
        );
        assert_ne!(hash("spq: b\ninput: x\noutput: y\n"), base);
        assert_ne!(hash("spq: a\ninput: z\noutput: y\n"), base);
        assert_ne!(hash("spq: a\noutput: y\n"), base);
        assert_ne!(hash("spq: a\ninput: x\noutput: z\n"), base);
        assert_ne!(hash("spq: a\ninput: x\noutput: y\nflags: -dynamic\n"), base);
        // A data file the test names is part of its content.
        let script = "script: cat f\ninputs:\n  - name: f\noutputs:\n  - name: stdout\n";
        fs::write(zdir.join("f"), "1").unwrap();
        let h1 = hash(script);
        fs::write(zdir.join("f"), "2").unwrap();
        assert_ne!(hash(script), h1);
    }
}
