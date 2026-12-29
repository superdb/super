//! Decoding ztest YAML files the way Go's ztest does with go-yaml
//! (`yamlparser.ParseFile` plus `yaml.NodeToValue` with
//! `DisallowUnknownField`).
//!
//! This builds a small node tree from saphyr-parser's events instead of
//! using serde, because the ztests need two things serde YAML libraries
//! drop: the `!!binary` tag (go-yaml decodes its base64 into a Go
//! string's bytes) and each document's position (Go's `ZTest.Line`).

use std::collections::HashMap;
use std::ops::Range;

use base64::Engine;
use saphyr_parser::{Event, Parser, ScalarStyle, Tag};

use super::{File, ZTest};

/// A YAML node, with aliases resolved.
#[derive(Debug, Clone)]
pub(super) enum Node {
    Scalar {
        value: String,
        style: ScalarStyle,
        tag: Option<Tag>,
        line: usize,
        /// Where it is in the text, in characters, with its anchor and
        /// tag.  For an alias, that's where the alias is.
        span: Range<usize>,
    },
    Seq(Vec<Node>, usize),
    Map(Vec<(Node, Node)>, usize),
}

impl Node {
    fn line(&self) -> usize {
        match self {
            Node::Scalar { line, .. } | Node::Seq(_, line) | Node::Map(_, line) => *line,
        }
    }

    fn is_null(&self) -> bool {
        match self {
            Node::Scalar {
                value, style, tag, ..
            } => match tag {
                Some(t) => t.is_yaml_core_schema() && t.suffix == "null",
                None => {
                    *style == ScalarStyle::Plain
                        && matches!(value.as_str(), "" | "~" | "null" | "Null" | "NULL")
                }
            },
            _ => false,
        }
    }

    fn err(&self, msg: impl std::fmt::Display) -> String {
        format!("line {}: {}", self.line(), msg)
    }

    /// The key and value of a mapping's field `name`.
    pub(super) fn field(&self, name: &str) -> Option<(&Node, &Node)> {
        let Node::Map(items, _) = self else {
            return None;
        };
        let is_name = |k: &Node| matches!(k, Node::Scalar { value, .. } if value == name);
        items.iter().find(|(k, _)| is_name(k)).map(|(k, v)| (k, v))
    }
}

/// A document in a YAML stream: its node (`None` if empty) and the line
/// Go reports for it.
struct Doc {
    node: Option<Node>,
    line: usize,
}

fn parse_docs(text: &str) -> Result<Vec<Doc>, String> {
    enum Frame {
        Seq(Vec<Node>, usize, usize),
        Map(Vec<(Node, Node)>, Option<Node>, usize, usize),
    }
    let mut docs = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut anchors: HashMap<usize, Node> = HashMap::new();
    let mut cur: Option<Doc> = None;
    for ev in Parser::new_from_str(text) {
        let (ev, span) = ev.map_err(|e| e.to_string())?;
        let line = span.start.line();
        let chars = span.start.index()..span.end.index();
        let mut done: Option<(Node, usize)> = None;
        match ev {
            Event::DocumentStart(explicit) => {
                // Go: the line after the "---" marker, or 1.
                let line = if explicit { line + 1 } else { 1 };
                cur = Some(Doc { node: None, line });
                anchors.clear();
            }
            Event::DocumentEnd => docs.extend(cur.take()),
            Event::Alias(id) => {
                let mut node = anchors
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| format!("line {line}: unknown alias"))?;
                if let Node::Scalar { span, .. } = &mut node {
                    *span = chars;
                }
                done = Some((node, 0));
            }
            Event::Scalar(value, style, anchor, tag) => {
                let node = Node::Scalar {
                    value: value.into_owned(),
                    style,
                    tag: tag.map(|t| t.into_owned()),
                    line,
                    span: chars,
                };
                done = Some((node, anchor));
            }
            Event::SequenceStart(anchor, _) => stack.push(Frame::Seq(Vec::new(), anchor, line)),
            Event::MappingStart(anchor, _) => {
                stack.push(Frame::Map(Vec::new(), None, anchor, line))
            }
            Event::SequenceEnd => match stack.pop() {
                Some(Frame::Seq(items, anchor, line)) => {
                    done = Some((Node::Seq(items, line), anchor))
                }
                _ => return Err("unbalanced sequence".into()),
            },
            Event::MappingEnd => match stack.pop() {
                Some(Frame::Map(items, None, anchor, line)) => {
                    done = Some((Node::Map(items, line), anchor))
                }
                _ => return Err("unbalanced mapping".into()),
            },
            Event::StreamStart | Event::StreamEnd | Event::Nothing => {}
        }
        let Some((node, anchor)) = done else { continue };
        if anchor != 0 {
            anchors.insert(anchor, node.clone());
        }
        match stack.last_mut() {
            Some(Frame::Seq(items, ..)) => items.push(node),
            Some(Frame::Map(items, key, ..)) => match key.take() {
                None => *key = Some(node),
                Some(k) => items.push((k, node)),
            },
            None => {
                let doc = cur.as_mut().ok_or("node outside a document")?;
                doc.node = Some(node);
            }
        }
    }
    Ok(docs)
}

/// The documents in a YAML stream, `None` for an empty one.
pub(super) fn nodes(text: &str) -> Result<Vec<Option<Node>>, String> {
    Ok(parse_docs(text)?.into_iter().map(|d| d.node).collect())
}

/// Decodes the ztests in a YAML stream, one per document.
pub fn decode(text: &str) -> Result<Vec<ZTest>, String> {
    let mut zs = Vec::new();
    for doc in parse_docs(text)? {
        let mut z = match &doc.node {
            None => ZTest::default(),
            Some(n) if n.is_null() => ZTest::default(),
            Some(n) => decode_ztest(n)?,
        };
        z.line = doc.line;
        zs.push(z);
    }
    Ok(zs)
}

/// The entries of a mapping, with `<<` merge keys expanded and duplicate
/// keys rejected, as go-yaml does.
fn fields(node: &Node, what: &str) -> Result<Vec<(String, Node)>, String> {
    let Node::Map(items, _) = node else {
        return Err(node.err(format!("expected a mapping for {what}")));
    };
    let mut out: Vec<(String, Node)> = Vec::new();
    let mut merged: Vec<(String, Node)> = Vec::new();
    for (k, v) in items {
        let Node::Scalar { value: key, .. } = k else {
            return Err(k.err("mapping key is not a string"));
        };
        if key == "<<" {
            let maps = match v {
                Node::Seq(ms, _) => ms.clone(),
                m => vec![m.clone()],
            };
            for m in &maps {
                merged.extend(fields(m, what)?);
            }
            continue;
        }
        if out.iter().any(|(k, _)| k == key) {
            return Err(k.err(format!("mapping key {key:?} already defined")));
        }
        out.push((key.clone(), v.clone()));
    }
    // Explicit keys override merged ones.
    for (k, v) in merged {
        if !out.iter().any(|(ok, _)| *ok == k) {
            out.push((k, v));
        }
    }
    Ok(out)
}

/// A scalar as the bytes of a Go string field, `None` for null.
/// `!!binary` scalars are base64-decoded.
fn bytes(node: &Node) -> Result<Option<Vec<u8>>, String> {
    if node.is_null() {
        return Ok(None);
    }
    let Node::Scalar { value, tag, .. } = node else {
        return Err(node.err("expected a string"));
    };
    if let Some(t) = tag
        && t.is_yaml_core_schema()
        && t.suffix == "binary"
    {
        let s: String = value.split_whitespace().collect();
        return base64::engine::general_purpose::STANDARD
            .decode(s)
            .map(Some)
            .map_err(|e| node.err(format!("!!binary: {e}")));
    }
    Ok(Some(value.clone().into_bytes()))
}

fn string(node: &Node) -> Result<String, String> {
    Ok(bytes(node)?
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default())
}

fn seq(node: &Node) -> Result<Option<&[Node]>, String> {
    if node.is_null() {
        return Ok(None);
    }
    match node {
        Node::Seq(items, _) => Ok(Some(items)),
        n => Err(n.err("expected a sequence")),
    }
}

fn decode_ztest(node: &Node) -> Result<ZTest, String> {
    let mut z = ZTest::default();
    for (key, v) in fields(node, "a ztest")? {
        match key.as_str() {
            "skip" => z.skip = string(&v)?,
            "tag" => z.tag = string(&v)?,
            "spq" => z.spq = string(&v)?,
            "flags" => z.flags = string(&v)?,
            "input" => z.input = bytes(&v)?,
            "output" => z.output = bytes(&v)?.unwrap_or_default(),
            "error" => z.error = string(&v)?,
            "script" => z.script = string(&v)?,
            "inputs" => z.inputs = files(&v)?,
            "outputs" => z.outputs = files(&v)?,
            "env" => {
                z.env = seq(&v)?
                    .map(|items| items.iter().map(string).collect())
                    .transpose()?
            }
            _ => return Err(v.err(format!("unknown field {key:?}"))),
        }
    }
    Ok(z)
}

fn files(node: &Node) -> Result<Option<Vec<File>>, String> {
    let Some(items) = seq(node)? else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for item in items {
        let mut f = File::default();
        if !item.is_null() {
            for (key, v) in fields(item, "a file")? {
                match key.as_str() {
                    "name" => f.name = string(&v)?,
                    "data" => f.data = bytes(&v)?,
                    "source" => f.source = string(&v)?,
                    "regexp" => f.re = string(&v)?,
                    _ => return Err(v.err(format!("unknown field {key:?}"))),
                }
            }
        }
        out.push(f);
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        let zs = decode("# c\nspq: a\n---\nspq: b\n---\n\nspq: c\n").unwrap();
        assert_eq!(zs.iter().map(|z| z.line).collect::<Vec<_>>(), [1, 4, 6]);
        let zs = decode("---\nspq: a\n").unwrap();
        assert_eq!(zs[0].line, 2);
    }

    #[test]
    fn scalars() {
        let zs = decode(
            "skip: true\nspq: 'x'\ninput: ''\noutput:\nerror: ~\nflags: 12\n---\ninput: null\n",
        )
        .unwrap();
        assert_eq!(zs[0].skip, "true");
        assert_eq!(zs[0].input.as_deref(), Some(&b""[..]));
        assert_eq!(zs[0].output, b"");
        assert_eq!(zs[0].error, "");
        assert_eq!(zs[0].flags, "12");
        assert_eq!(zs[1].input, None);
    }

    #[test]
    fn anchors_and_merge() {
        let zs = decode(
            "script: x\ninputs:\n  - &f\n    name: a\n    data: &d |\n      hi\n\
             outputs:\n  - <<: *f\n    name: b\n  - name: c\n    data: *d\n",
        )
        .unwrap();
        let outs = zs[0].outputs.as_ref().unwrap();
        assert_eq!(outs[0].name, "b");
        assert_eq!(outs[0].data.as_deref(), Some(&b"hi\n"[..]));
        assert_eq!(outs[1].data.as_deref(), Some(&b"hi\n"[..]));
    }

    #[test]
    fn errors() {
        assert!(
            decode("spq: a\nspq: b\n")
                .unwrap_err()
                .contains("already defined")
        );
        assert!(
            decode("spq: a\nbogus: 1\n")
                .unwrap_err()
                .contains("unknown field")
        );
        assert!(decode("spq: [a]\n").is_err());
        assert!(decode("spq: a\n  b: c\n").is_err());
    }
}
