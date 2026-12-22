//! A minimal extractor of SPQ-style ztests: just the top-level scalar
//! fields (`spq`, `input`, `flags`, `error`, `skip`) of each YAML document
//! in a ztest file (Go: `ZTest` in `ztest/ztest.go`).  It's a stand-in for
//! the real ztest runner (P0-4, `xtask`) and kept apart so it can be
//! swapped for that.
//!
//! It reads YAML events rather than yaml-rust2's documents because those
//! drop tags, and ztests use `!!binary` (base64) inputs.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use yaml_rust2::parser::{Event, Parser, Tag};
use yaml_rust2::scanner::TScalarStyle;

/// An SPQ-style ztest.
pub struct SpqTest {
    /// The YAML file, relative to the tree it was found in.
    pub file: PathBuf,
    /// The index of the test's document in the file.
    pub doc: usize,
    pub spq: String,
    pub input: Option<Vec<u8>>,
    pub flags: String,
    /// Whether the test expects an error (has an `error` field).
    pub expects_error: bool,
    /// Whether the test is skipped (has a `skip` field).
    pub skipped: bool,
}

impl SpqTest {
    pub fn name(&self) -> String {
        format!("{}#{}", self.file.display(), self.doc)
    }
}

/// Returns the YAML files under `ztests` directories (at any depth) under
/// `root`, sorted.
pub fn files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk(root, false, &mut out);
    out.sort();
    out
}

fn walk(dir: &Path, in_ztests: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if e.file_name() != ".git" {
                walk(&path, in_ztests || e.file_name() == "ztests", out);
            }
        } else if in_ztests && path.extension().is_some_and(|x| x == "yaml") {
            out.push(path);
        }
    }
}

/// Returns the SPQ-style tests in the ztest file `path` (relative to
/// `root` in the result).  Documents without `spq` (script-style tests) are
/// skipped.
pub fn spq_tests(root: &Path, path: &Path) -> Result<Vec<SpqTest>, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let file = path.strip_prefix(root).unwrap_or(path).to_path_buf();
    let mut out = Vec::new();
    for (doc, mut fields) in docs(&text)?.into_iter().enumerate() {
        let text = |v: Option<Vec<u8>>| v.map(|b| String::from_utf8_lossy(&b).into_owned());
        let Some(spq) = text(fields.remove("spq").flatten()).filter(|s| !s.is_empty()) else {
            continue;
        };
        out.push(SpqTest {
            file: file.clone(),
            doc,
            spq,
            input: fields.remove("input").flatten(),
            flags: text(fields.remove("flags").flatten()).unwrap_or_default(),
            expects_error: fields.contains_key("error"),
            skipped: fields.contains_key("skip"),
        });
    }
    Ok(out)
}

/// The top-level fields of a document: a scalar's value, or `None` for
/// null or a sequence or mapping.
type Fields = HashMap<String, Option<Vec<u8>>>;

fn docs(text: &str) -> Result<Vec<Fields>, String> {
    let mut parser = Parser::new_from_str(text);
    let mut docs = Vec::new();
    let mut anchors: HashMap<usize, Option<Vec<u8>>> = HashMap::new();
    let mut key: Option<String> = None;
    // Nesting below a top-level value (a sequence or mapping being skipped).
    let mut nested = 0;
    let mut in_top = false;
    loop {
        let (ev, _) = parser.next_token().map_err(|e| e.to_string())?;
        match ev {
            Event::StreamEnd => break,
            Event::DocumentStart => docs.push(Fields::new()),
            Event::MappingStart(..) | Event::SequenceStart(..) if nested > 0 => nested += 1,
            Event::MappingEnd | Event::SequenceEnd if nested > 0 => {
                nested -= 1;
                if nested == 0 {
                    let k = key.take().unwrap();
                    docs.last_mut().unwrap().insert(k, None);
                }
            }
            _ if nested > 0 => {}
            Event::MappingStart(..) if !in_top => in_top = true,
            Event::MappingEnd => in_top = false,
            Event::MappingStart(..) | Event::SequenceStart(..) if key.is_some() => nested = 1,
            Event::Scalar(v, style, anchor, tag) if in_top => match key.take() {
                None => key = Some(v),
                Some(k) => {
                    let val = scalar(v, style, tag.as_ref())?;
                    if anchor != 0 {
                        anchors.insert(anchor, val.clone());
                    }
                    docs.last_mut().unwrap().insert(k, val);
                }
            },
            Event::Alias(id) if in_top => {
                let k = key.take().ok_or("alias as a key")?;
                let val = anchors.get(&id).cloned().ok_or("alias of a non-scalar")?;
                docs.last_mut().unwrap().insert(k, val);
            }
            Event::DocumentEnd | Event::StreamStart | Event::Nothing => {}
            ev => return Err(format!("unexpected YAML event {ev:?}")),
        }
    }
    Ok(docs)
}

fn scalar(v: String, style: TScalarStyle, tag: Option<&Tag>) -> Result<Option<Vec<u8>>, String> {
    if tag.is_some_and(|t| t.suffix == "binary") {
        return base64(&v).map(Some);
    }
    if style == TScalarStyle::Plain && matches!(v.as_str(), "" | "~" | "null") {
        return Ok(None);
    }
    Ok(Some(v.into_bytes()))
}

fn base64(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("bad base64 character {:?}", c as char)),
        };
        acc = acc << 6 | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

#[test]
fn extract() {
    let text = "spq: values 1\ninput: &i |\n  {a:1}\noutputs:\n  - name: x\n    data: *i\n\
                ---\nspq: 'pass'\ninput: *i\nflags: -i sup\nerror: |\n  oops\n\
                ---\nscript: echo\n\
                ---\nskip: later\nspq: values 2\ninput: !!binary e3M6ImEifQo=\n";
    let d = docs(text).unwrap();
    assert_eq!(d.len(), 4);
    assert_eq!(d[0]["spq"].as_deref(), Some(&b"values 1"[..]));
    assert_eq!(d[0]["input"].as_deref(), Some(&b"{a:1}\n"[..]));
    assert_eq!(d[0]["outputs"], None);
    assert_eq!(d[1]["input"].as_deref(), Some(&b"{a:1}\n"[..]));
    assert_eq!(d[1]["flags"].as_deref(), Some(&b"-i sup"[..]));
    assert!(d[1].contains_key("error"));
    assert!(!d[2].contains_key("spq"));
    assert_eq!(d[3]["input"].as_deref(), Some(&b"{s:\"a\"}\n"[..]));
}
