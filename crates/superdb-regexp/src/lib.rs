//! Regular expressions, shared by the compiler, which checks patterns and
//! looks at their shape with [`syntax`], and the runtime, which matches with
//! the [`Regex`] that [`compile`] returns.

pub use regex::Regex;

pub mod syntax;
pub mod unicode;

pub use syntax::{ErrorCode, SyntaxError};

/// The limit on the size of a compiled expression, in bytes of heap.  Peak
/// memory while compiling is a few times this.
pub const SIZE_LIMIT: usize = 256 << 20;

/// Compiles `pattern`, whose syntax [`syntax`] describes.
pub fn compile(pattern: &str) -> Result<Regex, SyntaxError> {
    let ast = syntax::translate(pattern)?.ast;
    // The compiler recurses on the nesting of the expression, which the
    // parser limits.
    let result = stacker::grow(64 << 20, || {
        regex::RegexBuilder::new(&ast.to_string())
            .size_limit(SIZE_LIMIT)
            // The ASCII classes in the AST can nest deeper than the pattern.
            .nest_limit(syntax::NEST_LIMIT + 1)
            .build()
    });
    result.map_err(|err| {
        let code = match err {
            regex::Error::CompiledTooBig(_) => ErrorCode::Large,
            _ => ErrorCode::Internal,
        };
        SyntaxError::new(code, pattern)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors() {
        for (expr, want) in [
            ("*", "repetition operator missing expression: ``"),
            (r"a\8", r"backreferences are not supported: `\8`"),
            (r"é\q", r"unrecognized escape sequence: `\q`"),
            ("(a", "unclosed group: `(`"),
            ("a)", "unopened group: `)`"),
            ("[a", "unclosed character class: `[`"),
            (r"\p{Foo}", r"Unicode property not found: `\p{Foo}`"),
            (r"(?-u:\W)", r"pattern can match invalid UTF-8: `\W`"),
            (r"\pL{100000}", r"expression too large: `\pL{100000}`"),
        ] {
            let got = compile(expr).unwrap_err().to_string();
            assert_eq!(got, format!("error parsing regexp: {want}"), "{expr}");
        }
    }

    #[test]
    fn nesting() {
        let nest = |n| format!("{}a{}", "(".repeat(n), ")".repeat(n));
        assert_eq!(compile(&nest(1000)).unwrap().captures_len(), 1001);
        let err = compile(&nest(1001)).unwrap_err();
        assert!(err.to_string().contains("maximum number of nested"));
    }

    fn submatch(expr: &str, s: &str) -> Option<Vec<String>> {
        let re = compile(expr).unwrap_or_else(|err| panic!("{expr}: {err}"));
        let caps = re.captures(s)?;
        let text = |m: Option<regex::Match>| m.map_or("", |m| m.as_str()).to_string();
        Some(caps.iter().map(text).collect())
    }

    #[test]
    fn matches() {
        for (expr, s, want) in [
            ("(a)|(b)", "b", Some(vec!["b", "", "b"])),
            (r"\d+", "x١23", Some(vec!["23"])),
            (r"\w+", "héllo", Some(vec!["h"])),
            (r"\s", "\u{b}", None),
            (r"\S\D\W", "\u{b}é\u{a0}", Some(vec!["\u{b}é\u{a0}"])),
            (r"[^\w\s&&[^é]]", "a é-", Some(vec!["é"])),
            (r"\<é?foo\>", "éfoo", Some(vec!["foo"])),
            (r"(?x) a\ \d # b", "a 1", Some(vec!["a 1"])),
            (r"[[:alpha:]]+", "abc1", Some(vec!["abc"])),
            (r"\pL+", "héllo1", Some(vec!["héllo"])),
            (r"\p{Greek}+", "αβγ", Some(vec!["αβγ"])),
            ("[]a]+", "]a", Some(vec!["]a"])),
            (r"\x41\x{42}", "AB", Some(vec!["AB"])),
            ("^*x", "x", Some(vec!["x"])),
            ("(?U)a+", "aaa", Some(vec!["a"])),
            ("(?U)a+?", "aaa", Some(vec!["aaa"])),
            ("(?U:a+)a", "aaa", Some(vec!["aa"])),
            (r"\bfoo\b", "éfooé", Some(vec!["foo"])),
            ("(?m)^b$", "a\nb\nc", Some(vec!["b"])),
            ("(?s).+", "a\nb", Some(vec!["a\nb"])),
            (".+", "a\nb", Some(vec!["a"])),
            ("[^a]", "\n", Some(vec!["\n"])),
            ("(?i)k", "\u{212A}", Some(vec!["\u{212A}"])),
            ("(?i:a)b", "Ab", Some(vec!["Ab"])),
            ("(?i:a)b", "AB", None),
            ("x*", "", Some(vec![""])),
            ("", "abc", Some(vec![""])),
            (r"\p{Any}", "\u{10FFFF}", Some(vec!["\u{10FFFF}"])),
            (r"\P{Any}", "a", None),
            (r"\p{Lc}", "a", Some(vec!["a"])),
            (r"\p{letter}", "a", Some(vec!["a"])),
            (r"\p{ascii}+", "aé", Some(vec!["a"])),
            (r"[\d\s]+", "1 2x", Some(vec!["1 2"])),
            (r"[^\D]+", "a12", Some(vec!["12"])),
            (r"(?i)\w", "\u{212A}", Some(vec!["\u{212A}"])),
            (r"(?i)\W", "\u{212A}", None),
            (r"(?i)[^\W]", "\u{17F}", Some(vec!["\u{17F}"])),
            ("(?i)[[:upper:]]", "\u{17F}", Some(vec!["\u{17F}"])),
            (r"(?i)\p{Lu}", "é", Some(vec!["é"])),
            (r"(?i)\P{Lu}", "é", None),
            (r"(?i)\p{ascii}", "\u{212A}", Some(vec!["\u{212A}"])),
            ("(?i)k(?-i)k", "\u{212A}K", None),
            (r"ſ|\B", "sſS", Some(vec!["ſ"])),
            (r"\B|ſ", "sſS", Some(vec!["ſ"])),
        ] {
            let want = want.map(|v| v.into_iter().map(str::to_string).collect::<Vec<_>>());
            assert_eq!(submatch(expr, s), want, "{expr} on {s:?}");
        }
    }
}
