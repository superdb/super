//! The parts of Go's `encoding/csv` that the CSV reader and writer use:
//! a reader with `TrimLeadingSpace`, `ReuseRecord` and the default
//! `FieldsPerRecord` of zero (the first record sets the number of fields),
//! and a writer without `UseCRLF`.

use std::io::{BufRead, Write};

use crate::Error;
use crate::util::{decode_rune, is_space};

/// Go's `ErrFieldCount`.
const ERR_FIELD_COUNT: &str = "wrong number of fields";
/// Go's `ErrBareQuote`.
const ERR_BARE_QUOTE: &str = "bare \" in non-quoted-field";
/// Go's `ErrQuote`.
const ERR_QUOTE: &str = "extraneous or missing \" in quoted-field";

/// Go's `ParseError.Error`.
fn parse_error(start_line: usize, line: usize, column: usize, err: &str) -> Error {
    if err == ERR_FIELD_COUNT {
        return Error::new(format!("record on line {line}: {err}"));
    }
    if start_line != line {
        return Error::new(format!(
            "record on line {start_line}; parse error on line {line}, column {column}: {err}"
        ));
    }
    Error::new(format!(
        "parse error on line {line}, column {column}: {err}"
    ))
}

/// Go's `validDelim`.
pub fn valid_delim(c: char) -> bool {
    c != '\0' && c != '"' && c != '\r' && c != '\n' && c != char::REPLACEMENT_CHARACTER
}

/// Go's `csv.Reader`.
pub struct Reader<R> {
    r: R,
    comma: char,
    trim_leading_space: bool,
    /// The number of fields each record must have, once the first record
    /// sets it.
    fields_per_record: Option<usize>,
    num_line: usize,
    record: Vec<u8>,
    field_indexes: Vec<usize>,
}

impl<R: BufRead> Reader<R> {
    pub fn new(r: R, comma: char, trim_leading_space: bool) -> Reader<R> {
        Reader {
            r,
            comma,
            trim_leading_space,
            fields_per_record: None,
            num_line: 0,
            record: Vec::new(),
            field_indexes: Vec::new(),
        }
    }

    /// The field delimiter.
    pub fn comma(&self) -> char {
        self.comma
    }

    /// Go's `readLine`: the next line with its newline, if any, and with
    /// "\r\n" replaced by "\n" (or a final "\r" dropped).  `None` at the
    /// end of the input.
    fn read_line(&mut self) -> Result<Option<Vec<u8>>, Error> {
        let mut line = Vec::new();
        let n = self.r.read_until(b'\n', &mut line)?;
        if n == 0 {
            // Go counts a line even at EOF; it doesn't matter, since
            // nothing reports the line number after the end.
            self.num_line += 1;
            return Ok(None);
        }
        if line.last() != Some(&b'\n') && line.last() == Some(&b'\r') {
            line.pop();
        }
        self.num_line += 1;
        let k = line.len();
        if k >= 2 && line[k - 2] == b'\r' && line[k - 1] == b'\n' {
            line[k - 2] = b'\n';
            line.pop();
        }
        Ok(Some(line))
    }

    /// Go's `Read`: the next record, or `None` at the end of the input.
    /// Fields are returned as bytes, which may not be UTF-8.
    pub fn read(&mut self) -> Result<Option<Vec<Vec<u8>>>, Error> {
        let comma = self.comma;
        let mut comma_buf = [0u8; 4];
        let comma_bytes = comma.encode_utf8(&mut comma_buf).as_bytes().to_vec();
        let comma_len = comma_bytes.len();
        // Skip empty lines, including a final "\r", which read_line trims
        // to nothing.  (Go's readLine returns a final line without a
        // newline with no error, so the only error it returns, for an
        // input in memory, is EOF with an empty line.)
        let mut line = loop {
            match self.read_line()? {
                None => return Ok(None),
                Some(line) if line.is_empty() || line == b"\n" => continue,
                Some(line) => break line,
            }
        };
        let mut line_ref: &[u8] = &line;
        let rec_line = self.num_line;
        self.record.clear();
        self.field_indexes.clear();
        let (mut pos_line, mut pos_col) = (self.num_line, 1usize);
        let mut err: Option<Error> = None;
        'field: loop {
            if self.trim_leading_space {
                let i = index_func(line_ref, |c| !is_space(c));
                let i = match i {
                    Some(i) => i,
                    None => {
                        pos_col -= length_nl(line_ref);
                        line_ref.len()
                    }
                };
                line_ref = &line_ref[i..];
                pos_col += i;
            }
            if line_ref.is_empty() || line_ref[0] != b'"' {
                // A non-quoted field.
                let i = find(line_ref, &comma_bytes);
                let field = match i {
                    Some(i) => &line_ref[..i],
                    None => &line_ref[..line_ref.len() - length_nl(line_ref)],
                };
                if let Some(j) = field.iter().position(|&c| c == b'"') {
                    err = Some(parse_error(
                        rec_line,
                        self.num_line,
                        pos_col + j,
                        ERR_BARE_QUOTE,
                    ));
                    break 'field;
                }
                self.record.extend_from_slice(field);
                self.field_indexes.push(self.record.len());
                match i {
                    Some(i) => {
                        line_ref = &line_ref[i + comma_len..];
                        pos_col += i + comma_len;
                        continue 'field;
                    }
                    None => break 'field,
                }
            }
            // A quoted field.
            line_ref = &line_ref[1..];
            pos_col += 1;
            loop {
                if let Some(i) = line_ref.iter().position(|&c| c == b'"') {
                    self.record.extend_from_slice(&line_ref[..i]);
                    line_ref = &line_ref[i + 1..];
                    pos_col += i + 1;
                    let (rn, _) = decode_rune(line_ref);
                    if rn == Some('"') {
                        self.record.push(b'"');
                        line_ref = &line_ref[1..];
                        pos_col += 1;
                    } else if rn == Some(comma) {
                        line_ref = &line_ref[comma_len..];
                        pos_col += comma_len;
                        self.field_indexes.push(self.record.len());
                        continue 'field;
                    } else if length_nl(line_ref) == line_ref.len() {
                        self.field_indexes.push(self.record.len());
                        break 'field;
                    } else {
                        err = Some(parse_error(rec_line, self.num_line, pos_col - 1, ERR_QUOTE));
                        break 'field;
                    }
                } else if !line_ref.is_empty() {
                    self.record.extend_from_slice(line_ref);
                    pos_col += line_ref.len();
                    // Go ignores EOF here, so the empty line fails below.
                    line = self.read_line()?.unwrap_or_default();
                    if !line.is_empty() {
                        pos_line += 1;
                        pos_col = 1;
                    }
                    line_ref = &line;
                } else {
                    err = Some(parse_error(rec_line, pos_line, pos_col, ERR_QUOTE));
                    break 'field;
                }
            }
        }
        if let Some(err) = err {
            return Err(err);
        }
        let mut out = Vec::with_capacity(self.field_indexes.len());
        let mut pre = 0;
        for &idx in &self.field_indexes {
            out.push(self.record[pre..idx].to_vec());
            pre = idx;
        }
        match self.fields_per_record {
            Some(n) if out.len() != n => {
                return Err(parse_error(rec_line, rec_line, 1, ERR_FIELD_COUNT));
            }
            Some(_) => {}
            None => self.fields_per_record = Some(out.len()),
        }
        Ok(Some(out))
    }
}

/// Go's `lengthNL`.
fn length_nl(b: &[u8]) -> usize {
    usize::from(b.last() == Some(&b'\n'))
}

/// Go's `bytes.IndexFunc`: the byte index of the first rune (an invalid
/// byte is U+FFFD) for which `f` is true.
fn index_func(b: &[u8], f: impl Fn(char) -> bool) -> Option<usize> {
    let mut i = 0;
    while i < b.len() {
        let (r, n) = decode_rune(&b[i..]);
        if f(r.unwrap_or(char::REPLACEMENT_CHARACTER)) {
            return Some(i);
        }
        i += n;
    }
    None
}

/// The index of the first occurrence of `pat` in `b`.
fn find(b: &[u8], pat: &[u8]) -> Option<usize> {
    if pat.len() == 1 {
        return b.iter().position(|&c| c == pat[0]);
    }
    b.windows(pat.len()).position(|w| w == pat)
}

/// Go's `csv.Writer` (without `UseCRLF`).
pub struct Writer<W> {
    w: W,
    comma: char,
}

impl<W: Write> Writer<W> {
    pub fn new(w: W, comma: char) -> Writer<W> {
        Writer { w, comma }
    }

    /// Returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.w
    }

    /// Returns a mutable reference to the underlying writer.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.w
    }

    /// Go's `Write`: writes a record, quoting the fields that need it.
    pub fn write(&mut self, record: &[String]) -> Result<(), Error> {
        let mut out = String::new();
        for (n, field) in record.iter().enumerate() {
            self.push_field(&mut out, n, field);
        }
        self.write_line(&mut out)
    }

    /// Appends field `n` of a record to `line` as [`Writer::write`]
    /// would.
    pub fn push_field(&self, line: &mut String, n: usize, field: &str) {
        if n > 0 {
            line.push(self.comma);
        }
        if !self.field_needs_quotes(field) {
            line.push_str(field);
            return;
        }
        line.push('"');
        for c in field.chars() {
            match c {
                '"' => line.push_str("\"\""),
                c => line.push(c),
            }
        }
        line.push('"');
    }

    /// Writes the record whose fields [`Writer::push_field`] appended to
    /// `line`, as [`Writer::write`] would.
    pub fn write_line(&mut self, line: &mut String) -> Result<(), Error> {
        if !valid_delim(self.comma) {
            return Err(Error::new("csv: invalid field or comment delimiter"));
        }
        line.push('\n');
        self.w.write_all(line.as_bytes())?;
        Ok(())
    }

    /// Go's `fieldNeedsQuotes`.
    fn field_needs_quotes(&self, field: &str) -> bool {
        if field.is_empty() {
            return false;
        }
        if field == "\\." {
            return true;
        }
        if field.contains(self.comma) || field.contains(['"', '\r', '\n']) {
            return true;
        }
        field.chars().next().is_some_and(is_space)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(input: &str) -> Result<Vec<Vec<String>>, String> {
        let mut r = Reader::new(input.as_bytes(), ',', true);
        let mut out = Vec::new();
        loop {
            match r.read() {
                Ok(Some(rec)) => out.push(
                    rec.into_iter()
                        .map(|f| String::from_utf8(f).unwrap())
                        .collect(),
                ),
                Ok(None) => return Ok(out),
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    #[test]
    fn reader() {
        assert_eq!(read_all("a,b\n1,2\n").unwrap(), [["a", "b"], ["1", "2"]]);
        assert_eq!(
            read_all("a,b\r\n\n 1, 2").unwrap(),
            [["a", "b"], ["1", "2"]]
        );
        // A final lone "\r" is an empty line.
        assert_eq!(read_all("a\n\r").unwrap(), [["a"]]);
        assert_eq!(
            read_all("\"a\"\"b\",\"c\nd\"\n").unwrap(),
            [["a\"b", "c\nd"]]
        );
        assert_eq!(
            read_all("a,b\n1\n").unwrap_err(),
            "record on line 2: wrong number of fields"
        );
        assert_eq!(
            read_all("a\"b\n").unwrap_err(),
            "parse error on line 1, column 2: bare \" in non-quoted-field"
        );
        assert_eq!(
            read_all("\"a\"b\n").unwrap_err(),
            "parse error on line 1, column 3: extraneous or missing \" in quoted-field"
        );
        assert_eq!(
            read_all("\"a\nb").unwrap_err(),
            "record on line 1; parse error on line 2, column 2: \
             extraneous or missing \" in quoted-field"
        );
    }

    #[test]
    fn writer() {
        let mut w = Writer::new(Vec::new(), ',');
        w.write(&[
            "a".into(),
            "b,c".into(),
            " d".into(),
            "e\"f".into(),
            "".into(),
        ])
        .unwrap();
        assert_eq!(
            String::from_utf8(w.into_inner()).unwrap(),
            "a,\"b,c\",\" d\",\"e\"\"f\",\n"
        );
    }
}
