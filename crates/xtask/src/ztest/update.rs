//! Rewriting the expected output in a ztest file.

use std::collections::BTreeMap;

use saphyr_parser::ScalarStyle;

use super::ZTest;
use super::yaml::{self, Node};

/// The text of a ztest file with new expected output, and why some tests
/// can't have theirs.
pub struct Updated {
    pub text: String,
    /// By the test's index in the file.
    pub refused: BTreeMap<usize, String>,
}

/// Changes the tests in `text` to expect what the ones in `actual` (by
/// index) do.  It replaces only the values that differ, so comments, field
/// order and the other values stay as they are.
///
/// An alias (`output: *input`) is replaced and not what it refers to.
pub fn update(text: &str, actual: &BTreeMap<usize, ZTest>) -> Result<Updated, String> {
    if let Some(updated) = update_together(text, actual)? {
        return Ok(updated);
    }
    // Do those that can be done.
    let mut updated = Updated {
        text: text.into(),
        refused: BTreeMap::new(),
    };
    for (&i, z) in actual {
        match update_together(&updated.text, &BTreeMap::from([(i, z.clone())]))? {
            Some(u) => {
                updated.text = u.text;
                updated.refused.extend(u.refused);
            }
            None => {
                let why = "something else in the file refers to its output";
                updated.refused.insert(i, why.into());
            }
        }
    }
    Ok(updated)
}

/// [`update`], or `None` if that would change something else in the file,
/// e.g., an input that's an alias for an output.
fn update_together(text: &str, actual: &BTreeMap<usize, ZTest>) -> Result<Option<Updated>, String> {
    let mut want = yaml::decode(text)?;
    let nodes = yaml::nodes(text)?;
    let chars: Vec<char> = text.chars().collect();
    let mut edits = Vec::new();
    let mut refused = BTreeMap::new();
    for (&i, z) in actual {
        match test_edits(&chars, &nodes[i], &want[i], z) {
            Ok(e) => {
                edits.extend(e);
                want[i] = z.clone();
            }
            Err(e) => {
                refused.insert(i, e);
            }
        }
    }
    edits.sort_by_key(|e| e.start);
    let mut out = String::new();
    let mut pos = 0;
    for e in &edits {
        if e.start < pos {
            return Ok(None);
        }
        out.extend(&chars[pos..e.start]);
        out.push_str(&e.new);
        pos = e.end;
    }
    out.extend(&chars[pos..]);
    let Ok(mut got) = yaml::decode(&out) else {
        return Ok(None);
    };
    for z in got.iter_mut().chain(&mut want) {
        z.line = 0;
    }
    Ok((got == want).then_some(Updated { text: out, refused }))
}

/// Characters `start..end` of the file become `new`.
struct Edit {
    start: usize,
    end: usize,
    new: String,
}

fn test_edits(
    chars: &[char],
    node: &Option<Node>,
    old: &ZTest,
    new: &ZTest,
) -> Result<Vec<Edit>, String> {
    let Some(node) = node else {
        return Err("it's empty".into());
    };
    if old.error.is_empty() != new.error.is_empty() {
        return Err(if new.error.is_empty() {
            "its query doesn't fail anymore".into()
        } else {
            format!("its query fails: {}", new.error.trim_end())
        });
    }
    let mut edits = Vec::new();
    if old.output != new.output {
        edits.push(edit(chars, node, "output", &new.output)?);
    }
    if old.error != new.error {
        edits.push(edit(chars, node, "error", new.error.as_bytes())?);
    }
    let olds = old.outputs.iter().flatten();
    for (i, (old, new)) in olds.zip(new.outputs.iter().flatten()).enumerate() {
        if old.data != new.data {
            let file = match node.field("outputs") {
                Some((_, Node::Seq(files, _))) => &files[i],
                _ => return Err("its outputs aren't a list".into()),
            };
            let data = new.data.as_deref().unwrap_or_default();
            edits.push(edit(chars, file, "data", data)?);
        }
    }
    Ok(edits)
}

/// The edit that makes the value of `field` in the mapping `node` `new`.
fn edit(chars: &[char], node: &Node, field: &str, new: &[u8]) -> Result<Edit, String> {
    let missing = || format!("it has no {field} to replace (add {field}: \"\" to have one)");
    let (key, value) = node.field(field).ok_or_else(missing)?;
    let (
        Node::Scalar { span: key, .. },
        Node::Scalar {
            span, style, tag, ..
        },
    ) = (key, value)
    else {
        return Err(format!("its {field} isn't text"));
    };
    if span.is_empty() {
        return Err(missing());
    }
    if tag.is_some() {
        return Err(format!("its {field} has a YAML tag"));
    }
    let new = std::str::from_utf8(new)
        .ok()
        .filter(|s| s.chars().all(is_printable))
        .ok_or_else(|| format!("its {field} would have characters that YAML text can't"))?;
    let line_start = |i: usize| {
        chars[..i]
            .iter()
            .rposition(|&c| c == '\n')
            .map_or(0, |n| n + 1)
    };
    let key_col = key.start - line_start(key.start);

    // An anchor stays, since something may refer to it.
    let mut start = span.start;
    if chars[start] == '&' {
        while !chars[start].is_whitespace() {
            start += 1;
        }
        while chars[start].is_whitespace() {
            start += 1;
        }
    }
    let is_alias = chars[start] == '*';
    let is_block = !is_alias && matches!(style, ScalarStyle::Literal | ScalarStyle::Folded);
    let old = &chars[start..span.end];
    let header_len = old.iter().position(|&c| c == '\n').unwrap_or(old.len());
    let (header, content) = old.split_at(header_len);

    let last = old.iter().rposition(|c| !c.is_whitespace());
    let mut end = start + last.map_or(0, |n| n + 1);
    while end < chars.len() && chars[end] != '\n' {
        if !chars[end].is_whitespace() {
            return Err(format!("something follows its {field} on the same line"));
        }
        end += 1;
    }
    let last = chars[start..end].iter().rfind(|c| !c.is_whitespace());
    let is_quoted = matches!(style, ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted);
    if is_block && header.contains(&'#') || is_quoted && !is_alias && last != Some(&chars[start]) {
        return Err(format!("a comment follows its {field}"));
    }
    end = (end + 1).min(chars.len());

    // Blank lines after the value separate it from what's next, unless
    // they're part of the old value or would become part of the new one.
    if is_block && header.contains(&'+') || new.ends_with("\n\n") || new == "\n" {
        let blank = chars[end..].iter().take_while(|c| c.is_whitespace());
        let blank = blank.collect::<Vec<_>>();
        end += blank.iter().rposition(|&&c| c == '\n').map_or(0, |n| n + 1);
    }

    // Indent the text as the old text is, if that's by its first line.
    let indent = content
        .split(|&c| c == '\n')
        .find(|l| l.iter().any(|c| !c.is_whitespace()))
        .filter(|_| is_block && !header.iter().any(char::is_ascii_digit))
        .map_or(key_col + 2, |l| l.iter().take_while(|&&c| c == ' ').count());
    Ok(Edit {
        start,
        end,
        new: block(new, indent, key_col),
    })
}

/// Whether a YAML block scalar can hold `c`.
fn is_printable(c: char) -> bool {
    matches!(c, '\n' | '\t' | ' '..='~' | '\u{a0}'..='\u{fffd}' | '\u{10000}'..)
        && !matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}')
}

/// `text` as the value of a key that's at column `key_col`, through the
/// end of its last line.
fn block(text: &str, indent: usize, key_col: usize) -> String {
    if text.is_empty() {
        return "\"\"\n".into();
    }
    let mut out = String::from("|");
    // Without the indent, YAML takes it from the first line with text.
    let first = text.split('\n').find(|l| !l.is_empty()).unwrap_or("");
    if first.starts_with(' ') {
        out.push_str(&(indent - key_col).to_string());
    }
    let body = match text.strip_suffix('\n') {
        None => {
            out.push('-');
            text
        }
        Some(body) => {
            if body.is_empty() || body.ends_with('\n') {
                out.push('+');
            }
            body
        }
    };
    out.push('\n');
    for line in body.split('\n') {
        if !line.is_empty() {
            out.push_str(&" ".repeat(indent));
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text` with the output of its first test, and any error, made `new`.
    fn set(text: &str, new: &str) -> Result<String, String> {
        let mut z = yaml::decode(text)?.swap_remove(0);
        match &mut z.outputs {
            Some(files) => files[0].data = Some(new.into()),
            None if z.error.is_empty() => z.output = new.into(),
            None => z.error = new.into(),
        }
        let new = update(text, &BTreeMap::from([(0, z)]))?;
        match new.refused.into_values().next() {
            Some(e) => Err(e),
            None => Ok(new.text),
        }
    }

    #[test]
    fn replaces_only_the_value() {
        for (old, new) in [
            // Comments, blank lines and the next field stay.
            (
                "# c\nspq: x\noutput: |\n  1\n  2\n\n# d\nflags: -s\n",
                "# c\nspq: x\noutput: |\n  new\n\n# d\nflags: -s\n",
            ),
            ("spq: x\noutput: 1", "spq: x\noutput: |\n  new\n"),
            (
                "spq: x\noutput: \"1\\n\"\nflags: -s\n",
                "spq: x\noutput: |\n  new\nflags: -s\n",
            ),
            // So does the indentation.
            (
                "spq: x\noutput: |\n     1\n",
                "spq: x\noutput: |\n     new\n",
            ),
            (
                "spq: x\noutput: |+\n  1\n\n---\nspq: y\n",
                "spq: x\noutput: |\n  new\n---\nspq: y\n",
            ),
            (
                "spq: x\nerror: |\n  1\noutput: ''\n",
                "spq: x\nerror: |\n  new\noutput: ''\n",
            ),
            (
                "script: x\noutputs:\n  - name: stdout\n    data: |\n      1\n  - name: b\n    data: b\n",
                "script: x\noutputs:\n  - name: stdout\n    data: |\n      new\n  - name: b\n    data: b\n",
            ),
            // The input that the output is an alias for doesn't change.
            (
                "spq: x\ninput: &in |\n  1\noutput: *in\nflags: -s\n",
                "spq: x\ninput: &in |\n  1\noutput: |\n  new\nflags: -s\n",
            ),
            (
                "spq: x\noutput: &out |\n  1\n",
                "spq: x\noutput: &out |\n  new\n",
            ),
        ] {
            assert_eq!(set(old, "new\n").as_deref(), Ok(new), "{old}");
        }
    }

    #[test]
    fn any_text() {
        for new in [
            "",
            "\n",
            "\n\n",
            "a",
            "a\n",
            "a\n\n",
            "a\n\n\n",
            " a\nb\n",
            "\n  a\nb\n",
            "  \n",
            "  \na",
            "a\n  b\n\n c",
            "\ta\n",
            "# a\n",
            "---\n",
            "a: b\n",
            "\"\u{e9}\u{1f600}\n",
            "a  \n",
        ] {
            for old in [
                "spq: x\noutput: |\n  1\n\nflags: -s\n",
                "spq: x\noutput: |2+\n   1\n\nflags: -s\n",
                "spq: x\noutput: 1\n---\nspq: y\n",
                "spq: x\noutput: \"\"\n\n---\nspq: y\n",
                "spq: x\ninput: &in 1\noutput: *in\n\n\nflags: -s\n",
                "script: x\noutputs:\n  - name: a\n    data: |\n      1\n\n  - name: b\n    data: c\n",
            ] {
                // It checks that decoding the result gives `new`.
                set(old, new).unwrap_or_else(|e| panic!("{new:?} in {old:?}: {e}"));
            }
        }
    }

    #[test]
    fn refuses() {
        for (old, new, want) in [
            ("spq: x\n", "new\n", "has no output"),
            ("spq: x\noutput:\n", "new\n", "has no output"),
            ("spq: x\noutput: 1 # one\n", "new\n", "same line"),
            ("spq: x\noutput: '1' # it's\n", "new\n", "comment"),
            ("spq: x\noutput: | # c\n  1\n", "new\n", "comment"),
            ("{spq: x, output: 1}\n", "new\n", "same line"),
            ("spq: x\noutput: !!binary MQ==\n", "new\n", "tag"),
            ("spq: x\noutput: 1\n", "a\0\n", "characters"),
            ("spq: x\noutput: 1\n", "a\r\n", "characters"),
            ("spq: x\nerror: |\n  1\n", "", "doesn't fail"),
            (
                "spq: x\noutput: &a |\n  1\ninput: *a\n",
                "new\n",
                "something else",
            ),
        ] {
            let err = set(old, new).unwrap_err();
            assert!(err.contains(want), "{old:?}: {err}");
        }
    }

    #[test]
    fn one_refused() {
        let old =
            "spq: x\noutput: 1\n---\nspq: x\noutput: &a 1\ninput: *a\n---\nspq: x\noutput: 1\n";
        let mut zs = yaml::decode(old).unwrap();
        for z in &mut zs {
            z.output = "new\n".into();
        }
        let new = update(old, &zs.into_iter().enumerate().collect()).unwrap();
        assert_eq!(new.refused.into_keys().collect::<Vec<_>>(), [1]);
        assert_eq!(
            new.text,
            "spq: x\noutput: |\n  new\n---\nspq: x\noutput: &a 1\ninput: *a\n---\nspq: x\noutput: |\n  new\n"
        );
    }
}
