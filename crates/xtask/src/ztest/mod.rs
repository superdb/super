//! The ztest format and the logic for running one ztest.
//!
//! Ported from Go's `ztest/ztest.go` (and `ztest/shell.go`, in
//! [`shell`]) at the pinned super commit.  The YAML format, the field
//! checks, the skip rules, and the comparison of expected and actual
//! output follow Go's.
//!
//! A ztest file holds one or more YAML documents separated by `---`,
//! each a [`ZTest`].  A ztest is either SPQ-style (`spq`, `flags`,
//! `input`, `output`, `error`) or script-style (`script`, `inputs`,
//! `outputs`, `env`).  Either style may set `skip` or `tag`.
//!
//! Go runs SPQ-style tests in-process.  Here [`ExternalSuper`] runs them
//! with a `super` binary in a way that matches Go's in-process setup (see
//! its docs).
//!
//! Known differences from Go that no test in the pinned corpus hits, left
//! as is:
//!
//! * YAML scalars are decoded by saphyr-parser, not go-yaml, so the text
//!   of unusual plain scalars (e.g. `0x10` or `1e3` in a string field)
//!   may be normalized differently.
//! * Regexps run on Rust's `regex`, whose `\s`, `\b` and `\w` are
//!   Unicode-aware where Go's RE2 classes are ASCII-only.
//! * A test with both `spq` and `script` runs as a script test.  Go
//!   never runs one: its in-process run skips script tests and its script
//!   run skips SPQ tests.

pub mod flags;
pub mod shell;
pub mod update;
mod yaml;

use std::fs;
use std::io;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

pub use shell::{ShellOutput, run_shell};

/// An input or output file of a script-style test (Go's `File`).
///
/// `name` is the file's name relative to the directory where the script
/// runs.  For inputs, if neither `data` nor `source` is given, `name` is
/// also a file in the test's directory whose contents are used.  `name`
/// can also be `stdin` (inputs) or `stdout` or `stderr` (outputs).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct File {
    pub name: String,
    pub data: Option<Vec<u8>>,
    pub source: String,
    /// A regular expression the output must match (outputs only).
    pub re: String,
}

/// What [`File::load`] finds: literal contents or a regular expression.
pub enum Expected {
    Data(Vec<u8>),
    Re(Regex),
}

impl File {
    fn check(&self) -> Result<(), String> {
        if self.data.is_some() && !self.source.is_empty() {
            return Err(format!(
                "{}: must specify at most one of data or source",
                self.name
            ));
        }
        Ok(())
    }

    /// Go's `File.load`: data, then source, then regexp, then a file
    /// named `name` in `dir`.
    pub fn load(&self, dir: &Path) -> Result<Expected, String> {
        if let Some(data) = &self.data {
            return Ok(Expected::Data(data.clone()));
        }
        if !self.source.is_empty() {
            let path = dir.join(&self.source);
            return fs::read(&path)
                .map(Expected::Data)
                .map_err(|e| format!("open {}: {}", path.display(), e));
        }
        if !self.re.is_empty() {
            return Regex::new(&re2_compat(&self.re))
                .map(Expected::Re)
                .map_err(|e| e.to_string());
        }
        match fs::read(dir.join(&self.name)) {
            Ok(b) => Ok(Expected::Data(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err(format!("{}: no data source", self.name))
            }
            Err(e) => Err(format!("{}: {}", self.name, e)),
        }
    }
}

/// One ztest (Go's `ZTest`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ZTest {
    /// Line in the YAML file where this test's document starts (Go's
    /// `Line`): the line after its `---`, or 1 for a document without
    /// one.
    pub line: usize,
    pub skip: String,
    pub tag: String,

    // SPQ-style tests.
    pub spq: String,
    pub flags: String,
    pub input: Option<Vec<u8>>,
    pub output: Vec<u8>,
    pub error: String,

    // Script-style tests.
    pub script: String,
    pub inputs: Option<Vec<File>>,
    /// `None` when the field is missing, which [`ZTest::check`] rejects
    /// for a script test, as Go's nil slice check does.
    pub outputs: Option<Vec<File>>,
    pub env: Option<Vec<String>>,
}

/// Why a test failed.
#[derive(Debug)]
pub struct Failure {
    pub msg: String,
    /// The test with what it put out in place of what it expects, if
    /// nothing else is wrong (e.g., `super` didn't crash).
    pub actual: Option<Box<ZTest>>,
}

impl From<String> for Failure {
    fn from(msg: String) -> Failure {
        Failure { msg, actual: None }
    }
}

/// The test style, which decides how a test runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Spq,
    Script,
}

impl ZTest {
    pub fn style(&self) -> Style {
        if self.script.is_empty() {
            Style::Spq
        } else {
            Style::Script
        }
    }

    /// Go's `ZTest.check`.
    pub fn check(&self) -> Result<(), String> {
        if !self.script.is_empty() {
            let Some(outputs) = &self.outputs else {
                return Err("outputs field missing in a sh test".into());
            };
            for f in self.inputs.iter().flatten() {
                f.check()?;
                if !f.re.is_empty() {
                    return Err(format!("{}: cannot use regexp in an input", f.name));
                }
            }
            for f in outputs {
                f.check()?;
            }
        } else if self.spq.is_empty() {
            return Err("either a spq field or script field must be present".into());
        }
        Ok(())
    }

    /// Go's `ZTest.ShouldSkip`, minus the in-process/script-run cases,
    /// which don't apply since this runner runs both styles in one run.
    /// `ztest_tag` is the value of `ZTEST_TAG`.
    pub fn should_skip(&self, ztest_tag: &str) -> Option<String> {
        if !self.skip.is_empty() {
            return Some(self.skip.clone());
        }
        if !self.tag.is_empty() && self.tag != ztest_tag {
            return Some(format!(
                "tag {:?} does not match ZTEST_TAG={:?}",
                self.tag, ztest_tag
            ));
        }
        None
    }

    /// Go's `ZTest.diffInternal`: compare an SPQ test's output and error
    /// with the expected ones.
    pub fn diff_spq(&self, out: &[u8], err: Option<&str>) -> Result<(), String> {
        let mut msgs = Vec::new();
        if self.output != out {
            msgs.push(diff_err("output", &self.output, out));
        }
        let err_str = error_line(err);
        if self.error != err_str {
            msgs.push(diff_err("error", self.error.as_bytes(), err_str.as_bytes()));
        }
        // errors.Join separates messages with a newline.
        if msgs.is_empty() {
            Ok(())
        } else {
            Err(msgs.join("\n"))
        }
    }

    /// Go's `ZTest.RunInternal`, with the SPQ execution behind
    /// [`SpqRunner`].
    pub fn run_spq(&self, runner: &dyn SpqRunner, timeout: Duration) -> Result<(), Failure> {
        self.check().map_err(|e| format!("bad yaml format: {e}"))?;
        let res = runner.run(self, timeout)?;
        self.diff_spq(&res.output, res.error.as_deref())
            .map_err(|msg| Failure {
                msg,
                actual: (!res.crashed).then(|| {
                    Box::new(ZTest {
                        error: error_line(res.error.as_deref()),
                        output: res.output,
                        ..self.clone()
                    })
                }),
            })
    }

    /// Go's `ZTest.RunScript`.  `path` is the directory list put in front
    /// of `PATH` (Go's `ZTEST_PATH`), `test_dir` is the directory holding
    /// the YAML file, and `temp_dir` is where the script runs.
    pub fn run_script(
        &self,
        path: &str,
        test_dir: &Path,
        temp_dir: &Path,
        timeout: Duration,
    ) -> Result<(), Failure> {
        self.run_script_replacing(path, test_dir, temp_dir, timeout, &[])
    }

    /// [`ZTest::run_script`], with the inputs named in `replace` holding
    /// the data given there in place of their own.
    pub fn run_script_replacing(
        &self,
        path: &str,
        test_dir: &Path,
        temp_dir: &Path,
        timeout: Duration,
        replace: &[(&str, &[u8])],
    ) -> Result<(), Failure> {
        self.check().map_err(|e| format!("bad yaml format: {e}"))?;
        let mut stdin = None;
        for f in self.inputs.iter().flatten() {
            let b = match replace.iter().find(|(name, _)| *name == f.name) {
                Some((_, b)) => b.to_vec(),
                None => match f.load(test_dir)? {
                    Expected::Data(b) => b,
                    Expected::Re(_) => unreachable!("check rejects regexp inputs"),
                },
            };
            if f.name == "stdin" {
                stdin = Some(b);
                continue;
            }
            fs::write(temp_dir.join(&f.name), b)
                .map_err(|e| format!("open {}: {}", temp_dir.join(&f.name).display(), e))?;
        }
        let env = self.env.as_deref().unwrap_or_default();
        let out = run_shell(temp_dir, path, &self.script, stdin, env, &[], timeout)
            .map_err(|e| format!("script failed: {e}"))?;
        if let Some(e) = &out.error {
            return Err(format!(
                "script failed: {}\n=== stdout ===\n{}=== stderr ===\n{}",
                e,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
            .into());
        }
        let mut crashed = shows_crash(&out.stdout) || shows_crash(&out.stderr);
        let mut diff = None;
        let mut new = self.clone();
        for f in new.outputs.iter_mut().flatten() {
            let actual = match f.name.as_str() {
                "stdout" => out.stdout.clone(),
                "stderr" => out.stderr.clone(),
                name => match fs::read(temp_dir.join(name)) {
                    Ok(b) => b,
                    Err(e) => {
                        let msg =
                            format!("{}: open {}: {}", name, temp_dir.join(name).display(), e);
                        return Err(diff.unwrap_or(msg).into());
                    }
                },
            };
            match f.load(test_dir)? {
                Expected::Data(expected) => {
                    if expected != actual {
                        let msg = diff_err(&f.name, &expected, &actual);
                        if f.data.is_none() {
                            return Err(diff.unwrap_or(msg).into());
                        }
                        diff.get_or_insert(msg);
                        crashed |= shows_crash(&actual);
                        f.data = Some(actual);
                    }
                }
                Expected::Re(re) => {
                    // Go's MatchString on a string converted from
                    // arbitrary bytes; match on the lossy UTF-8 form.
                    let actual = String::from_utf8_lossy(&actual);
                    if !re.is_match(&actual) {
                        let msg = format!(
                            "{}: regexp {:?} does not match {:?}",
                            f.name,
                            re.as_str(),
                            actual
                        );
                        return Err(diff.unwrap_or(msg).into());
                    }
                }
            }
        }
        match diff {
            None => Ok(()),
            Some(msg) => Err(Failure {
                msg,
                actual: (!crashed).then(|| Box::new(new)),
            }),
        }
    }
}

/// Whether `text`, which a test's commands put out, shows that one of them
/// panicked or was killed by a signal.  Bash reports the latter, e.g.,
/// "bash: line 1: 4242 Abort trap: 6  super ..." for a stack overflow.  A
/// script can succeed regardless, as `! super ...` does.
fn shows_crash(text: &[u8]) -> bool {
    static CRASH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"panicked at |(?m)^bash: line \d+: +\d+ ").unwrap());
    CRASH.is_match(&String::from_utf8_lossy(text))
}

/// An error as a test's `error` has it: ending in a newline, or empty if
/// there's none.
fn error_line(err: Option<&str>) -> String {
    err.map_or(String::new(), |e| {
        format!("{}\n", e.strip_suffix('\n').unwrap_or(e))
    })
}

/// The result of running an SPQ-style test's query: its output and, if
/// it failed, its error message (Go's `runInternal` return values).
#[derive(Debug, Default)]
pub struct SpqResult {
    pub output: Vec<u8>,
    pub error: Option<String>,
    /// Whether `super` died (e.g., a panic or a signal) or failed without
    /// a message, so `error` isn't what the query should give.
    pub crashed: bool,
}

/// Runs an SPQ-style test's query.
///
/// [`ExternalSuper`] runs it with a `super` binary.
pub trait SpqRunner: Sync {
    /// Runs `z`'s query on its input.  An `Err` is a failure to run the
    /// test at all (e.g., a timeout), not a query error.
    fn run(&self, z: &ZTest, timeout: Duration) -> Result<SpqResult, String>;
}

/// Runs SPQ-style tests with a `super` binary, as
///
/// ```text
/// super -f=sup -pretty=0 [-static] <flags> -c <spq> [-]
/// ```
///
/// which reproduces Go's in-process setup in `runInternal`: the output
/// defaults are `-f=sup -pretty=0`, the test's flags follow them, static
/// type checking is on unless the flags include `-dynamic`, and the input,
/// if any, is standard input.  Standard input is a regular file holding
/// the input, so it is seekable like Go's in-memory input.  The query
/// runs in an empty temporary directory.
///
/// A nonzero exit is a query error whose message is standard error minus
/// the newline `super` adds.  A zero exit with output on standard error
/// is also reported as an error, so nothing `super` prints goes
/// unchecked.
///
/// Known divergences from Go's in-process run, none of which occur in
/// the pinned corpus:
///
/// * The `debug` operator's output: in process, Go's `vio.Copy` merges it
///   into the main output; the CLI writes it to standard error.
/// * `flags: -o <file>`: the CLI writes the output to that file, while in
///   process the output always goes to the test's buffer.
/// * CLI-only flags such as `-aggmem` or `-s` work here, but Go rejects
///   them in process, since its flag set has only input and output flags.
pub struct ExternalSuper {
    pub super_path: std::path::PathBuf,
    /// Extra environment variables for `super` (e.g. `SUPER_FUSEINPUT`).
    pub env: Vec<(String, String)>,
}

impl ExternalSuper {
    /// The arguments for `z`, after the binary name.
    pub fn args(z: &ZTest) -> Vec<String> {
        let mut args: Vec<String> = vec!["-f=sup".into(), "-pretty=0".into()];
        let flags: Vec<&str> = z.flags.split_whitespace().collect();
        // Go's runInternal sets env.Static = !inflags.Dynamic.
        if !is_dynamic(&flags) {
            args.push("-static".into());
        }
        args.extend(flags.iter().map(|s| s.to_string()));
        args.push("-c".into());
        args.push(z.spq.clone());
        if z.input.is_some() {
            args.push("-".into());
        }
        args
    }
}

/// Whether Go's flag package would leave `-dynamic` set after parsing
/// `flags`: it takes `-dynamic` or `--dynamic`, or `-dynamic=<bool>`
/// with the value parsed by `strconv.ParseBool`, and the last one wins.
pub(crate) fn is_dynamic(flags: &[&str]) -> bool {
    let mut dynamic = false;
    for f in flags {
        let Some(f) = f.strip_prefix("--").or_else(|| f.strip_prefix('-')) else {
            continue;
        };
        match f.split_once('=') {
            None if f == "dynamic" => dynamic = true,
            Some(("dynamic", v)) => {
                if let Some(b) = parse_bool(v) {
                    dynamic = b;
                }
            }
            _ => {}
        }
    }
    dynamic
}

/// Go's `strconv.ParseBool`.
fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

impl SpqRunner for ExternalSuper {
    fn run(&self, z: &ZTest, timeout: Duration) -> Result<SpqResult, String> {
        let dir = crate::cleanup::TempDir::new("ztest-spq").map_err(|e| e.to_string())?;
        let stdin = match &z.input {
            Some(input) => {
                let path = dir.path().join(".ztest-stdin");
                fs::write(&path, input).map_err(|e| e.to_string())?;
                Some(fs::File::open(&path).map_err(|e| e.to_string())?)
            }
            None => None,
        };
        let mut cmd = std::process::Command::new(&self.super_path);
        cmd.args(Self::args(z)).current_dir(dir.path());
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        let out = shell::run_command(cmd, stdin.map(shell::Stdin::File), timeout)?;
        if out.timed_out {
            return Err(format!("super timed out after {timeout:?}"));
        }
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let crashed = match out.error.as_deref() {
            None => false,
            Some(e) => e != "exit status 1" || stderr.trim().is_empty(),
        } || shows_crash(&out.stderr);
        let error = if out.error.is_some() || !stderr.is_empty() {
            // main prints the error with "%s\n".
            let msg = stderr.strip_suffix('\n').unwrap_or(&stderr);
            if msg.is_empty() {
                Some(out.error.unwrap_or_default())
            } else {
                Some(msg.to_string())
            }
        } else {
            None
        };
        Ok(SpqResult {
            output: out.stdout,
            error,
            crashed,
        })
    }
}

/// Translates a Go (RE2) regexp to Rust `regex` syntax.  The two agree
/// except that RE2 takes a `{` that doesn't start a valid repetition
/// (`{n}`, `{n,}`, `{n,m}`) as a literal, while `regex` rejects it, so
/// this escapes such braces.
pub fn re2_compat(re: &str) -> String {
    let chars: Vec<char> = re.chars().collect();
    let mut out = String::with_capacity(re.len());
    let mut i = 0;
    let mut in_class = false;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                out.push(c);
                if let Some(&n) = chars.get(i + 1) {
                    out.push(n);
                }
                i += 2;
                // \p{..}, \P{..} and \x{..} take their braces with them.
                if matches!(chars.get(i - 1), Some('p' | 'P' | 'x')) && chars.get(i) == Some(&'{') {
                    while let Some(&b) = chars.get(i) {
                        out.push(b);
                        i += 1;
                        if b == '}' {
                            break;
                        }
                    }
                }
                continue;
            }
            '[' if !in_class => {
                in_class = true;
                out.push(c);
                // A ']' first in a class (after an optional '^') is literal.
                if chars.get(i + 1) == Some(&'^') {
                    out.push('^');
                    i += 1;
                }
                if chars.get(i + 1) == Some(&']') {
                    out.push(']');
                    i += 1;
                }
            }
            ']' if in_class => {
                in_class = false;
                out.push(c);
            }
            '{' if !in_class && !is_repetition(&chars[i..]) => out.push_str("\\{"),
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

/// Whether `s` starts with `{n}`, `{n,}` or `{n,m}`.
fn is_repetition(s: &[char]) -> bool {
    let mut i = 1;
    let digits = |i: &mut usize| {
        let start = *i;
        while s.get(*i).is_some_and(|c| c.is_ascii_digit()) {
            *i += 1;
        }
        *i > start
    };
    if !digits(&mut i) {
        return false;
    }
    if s.get(i) == Some(&',') {
        i += 1;
        digits(&mut i);
    }
    s.get(i) == Some(&'}')
}

/// Go's `diffErr`: a unified diff of expected and actual with five lines
/// of context, or a diff of hex dumps if expected isn't valid UTF-8.
pub fn diff_err(name: &str, expected: &[u8], actual: &[u8]) -> String {
    let (expected, actual) = match std::str::from_utf8(expected) {
        Ok(e) => (e.to_string(), String::from_utf8_lossy(actual).into_owned()),
        Err(_) => (hex_dump(expected), hex_dump(actual)),
    };
    let diff = similar::TextDiff::from_lines(&expected, &actual);
    let udiff = diff
        .unified_diff()
        .context_radius(5)
        .header("expected", "actual")
        .to_string();
    format!("expected and actual {name} differ:\n{udiff}")
}

/// Go's `hex.Dump` format.
fn hex_dump(b: &[u8]) -> String {
    let mut s = String::new();
    for (i, chunk) in b.chunks(16).enumerate() {
        s.push_str(&format!("{:08x}  ", i * 16));
        for j in 0..16 {
            match chunk.get(j) {
                Some(c) => s.push_str(&format!("{c:02x} ")),
                None => s.push_str("   "),
            }
            if j == 7 {
                s.push(' ');
            }
        }
        s.push_str(" |");
        for &c in chunk {
            s.push(if (0x20..=0x7e).contains(&c) {
                c as char
            } else {
                '.'
            });
        }
        s.push_str("|\n");
    }
    s
}

/// Go's `FromYAMLFile`: parse the ztests in a YAML file.  Unknown fields
/// are errors, as with go-yaml's `DisallowUnknownField`.
pub fn from_yaml_file(path: &Path) -> Result<Vec<ZTest>, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    from_yaml_str(&text)
}

pub fn from_yaml_str(text: &str) -> Result<Vec<ZTest>, String> {
    yaml::decode(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_skip() {
        let z = ZTest {
            skip: "reason".into(),
            ..Default::default()
        };
        assert_eq!(z.should_skip(""), Some("reason".into()));
        let z = ZTest {
            tag: "x".into(),
            ..Default::default()
        };
        assert_eq!(
            z.should_skip(""),
            Some(r#"tag "x" does not match ZTEST_TAG="""#.into())
        );
        assert_eq!(z.should_skip("x"), None);
    }

    #[test]
    fn parse_multi_doc_and_lines() {
        let zs = from_yaml_str(
            "# comment\nspq: pass\ninput: &in |\n  1\noutput: *in\n---\nskip: true\nscript: echo\noutputs: []\n",
        )
        .unwrap();
        assert_eq!(zs.len(), 2);
        assert_eq!(zs[0].line, 1);
        assert_eq!(zs[0].input.as_deref(), Some(&b"1\n"[..]));
        assert_eq!(zs[0].output, b"1\n");
        assert_eq!(zs[1].line, 7);
        assert_eq!(zs[1].skip, "true");
        assert_eq!(zs[1].outputs, Some(vec![]));
        let zs = from_yaml_str("---\nspq: a\n---\nspq: b\n").unwrap();
        assert_eq!(zs.iter().map(|z| z.line).collect::<Vec<_>>(), [2, 4]);
    }

    #[test]
    fn parse_binary() {
        let zs =
            from_yaml_str("spq: x\ninput: !!binary e3M6\noutput: !!binary |\n  H4sI\n  AA==\n")
                .unwrap();
        assert_eq!(zs[0].input.as_deref(), Some(&b"{s:"[..]));
        assert_eq!(zs[0].output, b"\x1f\x8b\x08\x00");
    }

    #[test]
    fn parse_rejects_unknown_field() {
        assert!(from_yaml_str("spq: pass\nbogus: 1\n").is_err());
        assert!(from_yaml_str("script: x\noutputs:\n  - name: a\n    bogus: 1\n").is_err());
    }

    #[test]
    fn check() {
        assert!(ZTest::default().check().is_err());
        let z = ZTest {
            script: "true".into(),
            ..Default::default()
        };
        assert_eq!(z.check().unwrap_err(), "outputs field missing in a sh test");
        let z = ZTest {
            script: "true".into(),
            outputs: Some(vec![File {
                name: "a".into(),
                data: Some(vec![]),
                source: "b".into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert!(z.check().is_err());
    }

    #[test]
    fn diff_spq() {
        let z = ZTest {
            spq: "x".into(),
            output: "1\n".into(),
            error: "oops\n".into(),
            ..Default::default()
        };
        assert!(z.diff_spq(b"1\n", Some("oops")).is_ok());
        assert!(z.diff_spq(b"1\n", Some("oops\n")).is_ok());
        assert!(z.diff_spq(b"2\n", Some("oops")).is_err());
        assert!(z.diff_spq(b"1\n", None).is_err());
    }

    #[test]
    fn external_super_args() {
        let mut z = ZTest {
            spq: "count()".into(),
            flags: "-i json  -f json".into(),
            input: Some(b"{}".to_vec()),
            ..Default::default()
        };
        assert_eq!(
            ExternalSuper::args(&z),
            [
                "-f=sup",
                "-pretty=0",
                "-static",
                "-i",
                "json",
                "-f",
                "json",
                "-c",
                "count()",
                "-"
            ]
        );
        z.flags = "-dynamic".into();
        z.input = None;
        assert_eq!(
            ExternalSuper::args(&z),
            ["-f=sup", "-pretty=0", "-dynamic", "-c", "count()"]
        );
    }

    #[test]
    fn re2_braces() {
        assert_eq!(re2_compat(r"a{2}b{1,}c{1,3}"), r"a{2}b{1,}c{1,3}");
        assert_eq!(re2_compat("{\n  x{36}"), "\\{\n  x{36}");
        assert_eq!(re2_compat(r"\{[{]x{,2}"), r"\{[{]x\{,2}");
        assert_eq!(re2_compat(r"[]{]{"), r"[]{]\{");
        assert!(Regex::new(&re2_compat("{\n  name: \"p1\"\n}")).is_ok());
    }

    #[test]
    fn re2_escapes_with_braces() {
        for re in [
            r"^\p{Lu}",
            r"\P{Greek}x{2}",
            r"\x{41}",
            r"\pL{2}",
            r"[\p{Lu}]",
        ] {
            assert_eq!(re2_compat(re), re);
            assert!(Regex::new(&re2_compat(re)).is_ok(), "{re}");
        }
        assert!(Regex::new(&re2_compat(r"^\p{Lu}")).unwrap().is_match("A"));
        assert_eq!(re2_compat(r"\x41{"), r"\x41\{");
    }

    #[test]
    fn dynamic_flag_values() {
        for (flags, dynamic) in [
            ("-dynamic", true),
            ("--dynamic", true),
            ("-dynamic=true", true),
            ("-dynamic=1", true),
            ("-dynamic=t", true),
            ("-dynamic=T", true),
            ("-dynamic=TRUE", true),
            ("--dynamic=True", true),
            ("-dynamic=false", false),
            ("-dynamic=0", false),
            ("-dynamic=F", false),
            ("-dynamic -dynamic=False", false),
            ("-dynamic=0 -dynamic", true),
            ("-dynamicx", false),
            ("-i json", false),
        ] {
            let z = ZTest {
                spq: "x".into(),
                flags: flags.into(),
                ..Default::default()
            };
            let has_static = ExternalSuper::args(&z).iter().any(|a| a == "-static");
            assert_eq!(has_static, !dynamic, "{flags}");
        }
    }

    #[test]
    fn hex_dump_matches_go() {
        assert_eq!(
            hex_dump(b"\x00abc"),
            "00000000  00 61 62 63                                       |.abc|\n"
        );
    }

    // Port of Go's TestRunScript.
    #[test]
    fn run_script_outputs() {
        let test_dir = tempfile::tempdir().unwrap();
        fs::write(test_dir.path().join("testdirfile"), "testdirfile\n").unwrap();
        let s = |s: &str| Some(s.as_bytes().to_vec());
        let z = ZTest {
            script: "
                echo stdout
                echo stderr >&2
                touch empty
                echo notempty > notempty
                echo regexp > regexp
                echo testdirfile > testdirfile
                echo testdirfile > testdirfile2
                "
            .into(),
            outputs: Some(vec![
                File {
                    name: "stdout".into(),
                    data: s("stdout\n"),
                    ..Default::default()
                },
                File {
                    name: "stderr".into(),
                    data: s("stderr\n"),
                    ..Default::default()
                },
                File {
                    name: "empty".into(),
                    data: s(""),
                    ..Default::default()
                },
                File {
                    name: "notempty".into(),
                    data: s("notempty\n"),
                    ..Default::default()
                },
                File {
                    name: "regexp".into(),
                    re: "^re".into(),
                    ..Default::default()
                },
                File {
                    name: "testdirfile".into(),
                    ..Default::default()
                },
                File {
                    name: "testdirfile2".into(),
                    source: "testdirfile".into(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        z.run_script("", test_dir.path(), tmp.path(), Duration::from_secs(30))
            .unwrap();
    }

    #[test]
    fn run_script_error() {
        let z = ZTest {
            script: "echo 1; echo 2 >&2; exit 3".into(),
            outputs: Some(vec![]),
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        let err = z
            .run_script("", Path::new(""), tmp.path(), Duration::from_secs(30))
            .unwrap_err();
        assert!(err.actual.is_none());
        assert_eq!(
            err.msg,
            "script failed: exit status 3\n=== stdout ===\n1\n=== stderr ===\n2\n"
        );
    }

    #[test]
    fn run_script_mismatch() {
        let z = ZTest {
            script: "echo actual".into(),
            outputs: Some(vec![File {
                name: "stdout".into(),
                data: Some(b"expected\n".to_vec()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        let err = z
            .run_script("", Path::new(""), tmp.path(), Duration::from_secs(30))
            .unwrap_err();
        let msg = err.msg;
        assert!(
            msg.starts_with("expected and actual stdout differ:\n"),
            "{msg}"
        );
        assert!(msg.contains("-expected\n+actual\n"), "{msg}");
        let outputs = err.actual.unwrap().outputs.unwrap();
        assert_eq!(outputs[0].data.as_deref(), Some(&b"actual\n"[..]));
    }

    #[test]
    fn run_script_timeout() {
        let z = ZTest {
            script: "sleep 30".into(),
            outputs: Some(vec![]),
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        let err = z
            .run_script("", Path::new(""), tmp.path(), Duration::from_millis(300))
            .unwrap_err();
        assert!(err.msg.contains("timed out"), "{}", err.msg);
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
