//! Query source text made of plain text and files, with the positions and
//! formatting of errors in it.
//!
//! Go: `compiler/srcfiles` (`list.go`, `file.go`, `error.go`).
//!
//! Go's `Error` holds a pointer to its `List` to format itself.  Here a
//! [`List`] keeps its text and files behind an `Arc` that its errors share.

use std::fmt;
use std::io::Read;
use std::sync::Arc;

/// An input to [`concat`]: plain query text or a file to read.  (Go's
/// `Input` interface with `PlainInput` and `FileInput`.)
#[derive(Clone, Debug)]
pub enum Input {
    /// Source text.  `name`, if not empty, names its source (e.g., a file
    /// that was read by the caller) in error messages.
    Plain {
        name: String,
        text: String,
    },
    File {
        name: String,
    },
}

/// Go's `*fs.PathError` for `op` on the file `name`: Go's message for an
/// OS error is the C library's in lower case, without Rust's "(os error
/// N)".
fn go_path_error(op: &str, name: &str, e: std::io::Error) -> std::io::Error {
    let mut msg = e.to_string();
    if e.raw_os_error().is_some() {
        if let Some(i) = msg.rfind(" (os error ") {
            msg.truncate(i);
        }
        if let Some(c) = msg.chars().next() {
            msg.replace_range(..c.len_utf8(), &c.to_lowercase().to_string());
        }
    }
    std::io::Error::new(e.kind(), format!("{op} {name}: {msg}"))
}

impl Input {
    /// Returns the input's text.  An error reading a file says what failed
    /// and names the file, as Go's (from `os.ReadFile`) does, e.g., `open
    /// x.spq: no such file or directory`.
    fn load(&self) -> std::io::Result<String> {
        match self {
            Input::Plain { text, .. } => Ok(text.clone()),
            Input::File { name } => {
                let mut bytes = Vec::new();
                std::fs::File::open(name)
                    .map_err(|e| go_path_error("open", name, e))?
                    .read_to_end(&mut bytes)
                    .map_err(|e| go_path_error("read", name, e))?;
                // Go reads bytes; a Rust string must be UTF-8, so a file
                // that isn't is an error here (see port/DIVERGENCES.md).
                String::from_utf8(bytes).map_err(|e| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("{name}: {}", e.utf8_error()),
                    )
                })
            }
        }
    }

    fn name(&self) -> &str {
        match self {
            Input::Plain { name, .. } | Input::File { name } => name,
        }
    }
}

/// Returns the input list of one plain, unnamed query text.
pub fn plain(src: &str) -> Vec<Input> {
    vec![Input::Plain {
        name: String::new(),
        text: src.to_string(),
    }]
}

/// The text and files of a [`List`], which its errors share.
#[derive(Debug)]
struct Source {
    text: String,
    files: Vec<File>,
}

#[derive(Clone, Debug)]
pub struct List {
    src: Arc<Source>,
    errors: ErrorList,
}

impl List {
    /// The concatenated text of all the inputs.
    pub fn text(&self) -> &str {
        &self.src.text
    }

    pub fn files(&self) -> &[File] {
        &self.src.files
    }

    pub fn add_error(&mut self, msg: &str, pos: i64, end: i64) {
        self.add_error_help(msg, "", pos, end);
    }

    /// Adds an error with what to do about it, lines shown after the
    /// error's position unless an error before it has the same.
    pub fn add_error_help(&mut self, msg: &str, help: &str, pos: i64, end: i64) {
        let list = self.clone();
        self.errors.append(&list, msg, pos, end);
        if !self.errors.0.iter().any(|e| e.help == help) {
            self.errors.0.last_mut().expect("an error").help = help.to_string();
        }
    }

    /// Sets what to do about all of the errors, shown after the first.
    pub fn set_help(&mut self, help: &str) {
        if let Some(e) = self.errors.0.first_mut() {
            e.help = help.to_string();
        }
    }

    pub fn error_count(&self) -> usize {
        self.errors.0.len()
    }

    /// Reports whether an error was added at a position from `pos` to
    /// `end`, inclusive.
    pub fn has_error_within(&self, pos: i64, end: i64) -> bool {
        pos >= 0 && self.errors.0.iter().any(|e| e.pos >= pos && e.pos <= end)
    }

    /// Returns the errors added to the list, if any.
    pub fn error(&self) -> Result<(), ErrorList> {
        if self.errors.0.is_empty() {
            return Ok(());
        }
        Err(self.errors.clone())
    }

    pub fn file_of(&self, pos: i64) -> &File {
        let i = self.src.files.partition_point(|f| f.start as i64 <= pos);
        &self.src.files[i - 1]
    }
}

/// Reads in the indicated files and concatenates their content with
/// newlines appending the final query text.
pub fn concat(inputs: &[Input]) -> std::io::Result<List> {
    let mut b = String::new();
    let mut files = Vec::new();
    let mut need_sep = false;
    for input in inputs {
        // Empty string is the unnamed query text while the included files
        // all have names.
        let bytes = input.load()?;
        // Skip over any empties.
        if !bytes.is_empty() {
            // Separate file content with a newline but only when needed.
            // Go records the file's start before the newline, so positions
            // in it are off by one (see port/DIVERGENCES.md).
            if need_sep {
                b.push('\n');
            }
            files.push(File::new(input.name(), b.len(), bytes.as_bytes()));
            b.push_str(&bytes);
            // Go's unicode.IsSpace(rune(last byte)).
            need_sep = !is_space(*bytes.as_bytes().last().unwrap() as char);
        }
    }
    Ok(List {
        src: Arc::new(Source { text: b, files }),
        errors: ErrorList::default(),
    })
}

/// Go's `unicode.IsSpace` for a rune converted from a byte.
fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{85}' | '\u{A0}'
    )
}

/// Holds source file offsets.
#[derive(Clone, Debug)]
pub struct File {
    pub name: String,
    lines: Vec<usize>,
    size: usize,
    start: usize,
}

impl File {
    fn new(name: &str, start: usize, src: &[u8]) -> File {
        let mut lines = Vec::new();
        let mut line: i64 = 0;
        for (offset, b) in src.iter().enumerate() {
            if line >= 0 {
                lines.push(line as usize);
            }
            line = -1;
            if *b == b'\n' {
                line = offset as i64 + 1;
            }
        }
        File {
            name: name.to_string(),
            lines,
            size: src.len(),
            start,
        }
    }

    pub fn position(&self, pos: i64) -> Position {
        const INVALID: Position = Position {
            pos: -1,
            offset: -1,
            line: -1,
            column: -1,
        };
        if pos < 0 {
            return INVALID;
        }
        let offset = pos - self.start as i64;
        let i = search_line(&self.lines, offset);
        if i < 0 {
            return INVALID;
        }
        Position {
            pos,
            offset,
            line: i + 1,
            column: offset - self.lines[i as usize] as i64 + 1,
        }
    }

    pub fn line_of_pos(&self, src: &str, pos: i64) -> String {
        let i = search_line(&self.lines, pos - self.start as i64) as usize;
        let start = self.lines[i];
        let mut end = self.size;
        if i + 1 < self.lines.len() {
            end = self.lines[i + 1];
        }
        let mut b = &src.as_bytes()[self.start + start..self.start + end];
        if b.last() == Some(&b'\n') {
            b = &b[..b.len() - 1];
        }
        String::from_utf8_lossy(b).into_owned()
    }
}

fn search_line(lines: &[usize], offset: i64) -> i64 {
    lines.partition_point(|&l| l as i64 <= offset) as i64 - 1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    /// Offset relative to entire source text in List.Text.
    pub pos: i64,
    /// Offset relative to local source text in this File.
    pub offset: i64,
    /// 1-based line number.
    pub line: i64,
    /// 1-based column number.
    pub column: i64,
}

impl Position {
    pub fn is_valid(&self) -> bool {
        self.pos >= 0
    }
}

/// A list of [`Error`]s.
#[derive(Clone, Debug, Default)]
pub struct ErrorList(pub Vec<Error>);

impl ErrorList {
    /// Appends an Error to e.
    pub fn append(&mut self, list: &List, msg: &str, pos: i64, end: i64) {
        self.0.push(Error {
            msg: msg.to_string(),
            help: String::new(),
            pos,
            end,
            list: Some(list.src.clone()),
        });
    }
}

/// Concatenates the errors with a newline between each.
impl fmt::Display for ErrorList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, err) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str("\n")?;
            }
            write!(f, "{err}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ErrorList {}

#[derive(Clone, Debug)]
pub struct Error {
    pub msg: String,
    /// What to do about the error, if anything.
    pub help: String,
    pub pos: i64,
    pub end: i64,
    list: Option<Arc<Source>>,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(list) = self.list.as_ref().filter(|_| self.pos >= 0) else {
            return f.write_str(&self.msg);
        };
        let i = list.files.partition_point(|x| x.start as i64 <= self.pos);
        let file = &list.files[i - 1];
        let start = file.position(self.pos);
        let end = file.position(self.end);
        let mut b = self.msg.clone();
        if !file.name.is_empty() {
            b.push_str(&format!(" in {}", file.name));
        }
        let line = file.line_of_pos(&list.text, self.pos);
        b.push_str(&format!(
            " at line {}, column {}:\n{}\n",
            start.line, start.column, line
        ));
        if end.is_valid() {
            format_span_error(&mut b, &line, start, end);
        } else {
            format_point_error(&mut b, start);
        }
        if !self.help.is_empty() {
            b.push('\n');
            b.push_str(&self.help);
        }
        f.write_str(&b)
    }
}

fn format_span_error(b: &mut String, line: &str, start: Position, end: Position) {
    b.push_str(&" ".repeat((start.column - 1).max(0) as usize));
    let mut n = end.column - start.column + 1;
    if start.line != end.line {
        n = line.len() as i64 - start.column + 1;
    }
    b.push_str(&"~".repeat(n.max(0) as usize));
}

fn format_point_error(b: &mut String, start: Position) {
    let col = start.column - 1;
    for k in 0..col {
        if k >= col - 4 && k != col - 1 {
            b.push('=');
        } else {
            b.push(' ');
        }
    }
    b.push_str("^ ===");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn point_error() {
        let mut l = concat(&plain("count() by ,x,y")).unwrap();
        l.add_error("parse error", 11, -1);
        assert_eq!(
            l.error().unwrap_err().to_string(),
            "parse error at line 1, column 12:\ncount() by ,x,y\n       === ^ ==="
        );
    }

    #[test]
    fn files_and_lines() {
        let inputs = vec![
            Input::Plain {
                name: "a.spq".into(),
                text: "values 1\n".into(),
            },
            Input::Plain {
                name: "b.spq".into(),
                text: "x\n| y".into(),
            },
        ];
        let mut l = concat(&inputs).unwrap();
        assert_eq!(l.text(), "values 1\nx\n| y");
        l.add_error("oops", 11, 13);
        assert_eq!(
            l.error().unwrap_err().to_string(),
            "oops in b.spq at line 2, column 1:\n| y\n~~~"
        );
    }

    /// When Concat separates two inputs with a newline, Go records the
    /// second file as starting at the newline, so positions in it are off
    /// by one (a Go bug; see port/DIVERGENCES.md).  Go reports this error
    /// at column 4 of a blank line.
    #[test]
    fn separator_doesnt_offset_file() {
        let inputs = vec![
            Input::Plain {
                name: "a.spq".into(),
                text: "values 1".into(),
            },
            Input::Plain {
                name: "b.spq".into(),
                text: "| ,".into(),
            },
        ];
        let mut l = concat(&inputs).unwrap();
        assert_eq!(l.text(), "values 1\n| ,");
        l.add_error("parse error", 11, -1);
        assert_eq!(
            l.error().unwrap_err().to_string(),
            "parse error in b.spq at line 1, column 3:\n| ,\n= ^ ==="
        );
        // An error at the end of the first file, at the newline.
        let mut l = concat(&inputs).unwrap();
        l.add_error("parse error", 8, -1);
        assert_eq!(
            l.error().unwrap_err().to_string(),
            "parse error in a.spq at line 1, column 9:\nvalues 1\n    === ^ ==="
        );
    }

    // Unix's error texts (Go's on Windows are the system's).
    #[cfg(unix)]
    #[test]
    fn file_errors_name_the_file() {
        let dir = std::env::temp_dir().join(format!("srcfiles-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("nosuch.spq").display().to_string();
        let err = concat(&[Input::File {
            name: missing.clone(),
        }])
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("open {missing}: no such file or directory")
        );
        let name = dir.display().to_string();
        let err = concat(&[Input::File { name: name.clone() }]).unwrap_err();
        assert_eq!(err.to_string(), format!("read {name}: is a directory"));
        let latin1 = dir.join("latin1.spq");
        std::fs::write(&latin1, b"values '\xe9'").unwrap();
        let name = latin1.display().to_string();
        let err = concat(&[Input::File { name: name.clone() }]).unwrap_err();
        assert!(err.to_string().starts_with(&format!("{name}: ")), "{err}");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
