//! Parsing and inspecting regular expressions with the `regex-syntax`
//! crate.
//!
//! The syntax is the `regex` crate's except that `\d`, `\s`, `\w` and `\b`
//! are ASCII, as they are in RE2.

use std::fmt;

use regex_syntax::ast::{self, Ast, ClassSet, ClassSetItem};
pub use regex_syntax::hir::literal::Extractor;
use regex_syntax::hir::{self, ClassUnicode, ClassUnicodeRange};
pub use regex_syntax::hir::{Dot, Hir, HirKind, Look};

/// The limit on the nesting of an expression, which bounds the recursion
/// here and in the NFA compiler.
const NEST_LIMIT: u32 = 1000;

/// Checks the syntax of `pattern`.
pub fn check(pattern: &str) -> Result<(), SyntaxError> {
    translate(pattern).map(|_| ())
}

/// The number of capture groups in `pattern`.
pub fn num_captures(pattern: &str) -> Result<usize, SyntaxError> {
    Ok(translate(pattern)?.names.len() - 1)
}

/// Returns `pattern` as an [`Hir`], or `None` if it's invalid.
pub fn parse(pattern: &str) -> Option<Hir> {
    Some(translate(pattern).ok()?.hir)
}

/// If `pattern` matches just a literal string, such as `foo`, or a literal
/// ignoring case, such as `(?i)foo`, returns the literal and whether case is
/// ignored.  A literal holding U+FFFD isn't one.
pub fn parse_literal(pattern: &str) -> Option<(String, bool)> {
    let hir = parse(pattern)?;
    let (literal, fold) = match hir.kind() {
        HirKind::Literal(lit) => (String::from_utf8(lit.0.to_vec()).ok()?, false),
        HirKind::Concat(subs) => (fold_literal(subs)?, true),
        HirKind::Class(_) => (fold_literal(std::slice::from_ref(&hir))?, true),
        _ => return None,
    };
    (!literal.contains(char::REPLACEMENT_CHARACTER)).then_some((literal, fold))
}

/// The literal that the concatenation of `subs` matches ignoring case, if
/// there is one.  Each of its letters is a class of the letter's variants.
fn fold_literal(subs: &[Hir]) -> Option<String> {
    let variants = |c| {
        let mut class = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
        class.case_fold_simple();
        class
    };
    let mut out = String::new();
    for sub in subs {
        match sub.kind() {
            HirKind::Literal(lit) => {
                let s = std::str::from_utf8(&lit.0).ok()?;
                if s.chars().any(|c| variants(c).literal().is_none()) {
                    return None;
                }
                out.push_str(s);
            }
            HirKind::Class(hir::Class::Unicode(class)) => {
                let c = class.ranges().first()?.start();
                if variants(c) != *class {
                    return None;
                }
                out.push(c);
            }
            _ => return None,
        }
    }
    Some(out)
}

/// A parsed pattern.
pub(crate) struct Translated {
    pub hir: Hir,
    /// The name of each capture group, "" for an unnamed one, with the
    /// whole match (group 0) first.
    pub names: Vec<String>,
}

/// Parses `pattern`.
pub(crate) fn translate(pattern: &str) -> Result<Translated, SyntaxError> {
    let err = |code, span: &ast::Span| {
        SyntaxError::new(code, &pattern[span.start.offset..span.end.offset])
    };
    let mut ast = ast::parse::ParserBuilder::new()
        .nest_limit(NEST_LIMIT)
        .build()
        .parse(pattern)
        .map_err(|e| err(ErrorCode::Ast(e.kind().clone()), e.span()))?;
    let mut names = vec![String::new()];
    rewrite(&mut ast, &mut names);
    // The names come from the AST because the HIR drops the groups in x{0}.
    let hir = hir::translate::Translator::new()
        .translate(pattern, &ast)
        .map_err(|e| err(ErrorCode::Hir(e.kind().clone()), e.span()))?;
    Ok(Translated { hir, names })
}

/// Makes the Perl classes and word boundaries in `ast` ASCII and appends the
/// names of its capture groups to `names`.
fn rewrite(ast: &mut Ast, names: &mut Vec<String>) {
    stacker::maybe_grow(128 << 10, 4 << 20, || match ast {
        Ast::ClassPerl(class) => *ast = Ast::ClassBracketed(ascii_class(class)),
        Ast::ClassBracketed(class) => rewrite_class(&mut class.kind),
        Ast::Assertion(a) => {
            use ast::AssertionKind::*;
            if !matches!(a.kind, StartLine | EndLine | StartText | EndText) {
                let mut ascii = parse_builtin("(?-u:)");
                if let Ast::Group(group) = &mut ascii {
                    *group.ast = Ast::Assertion(a.clone());
                }
                *ast = ascii;
            }
        }
        Ast::Repetition(rep) => rewrite(&mut rep.ast, names),
        Ast::Group(group) => {
            match &group.kind {
                ast::GroupKind::CaptureIndex(_) => names.push(String::new()),
                ast::GroupKind::CaptureName { name, .. } => names.push(name.name.clone()),
                ast::GroupKind::NonCapturing(_) => {}
            }
            rewrite(&mut group.ast, names);
        }
        Ast::Alternation(alt) => alt.asts.iter_mut().for_each(|a| rewrite(a, names)),
        Ast::Concat(concat) => concat.asts.iter_mut().for_each(|a| rewrite(a, names)),
        Ast::Empty(_) | Ast::Flags(_) | Ast::Literal(_) | Ast::Dot(_) | Ast::ClassUnicode(_) => {}
    })
}

/// Makes the Perl classes in `set` ASCII.
fn rewrite_class(set: &mut ClassSet) {
    stacker::maybe_grow(128 << 10, 4 << 20, || match set {
        ClassSet::Item(item) => rewrite_class_item(item),
        ClassSet::BinaryOp(op) => {
            rewrite_class(&mut op.lhs);
            rewrite_class(&mut op.rhs);
        }
    })
}

fn rewrite_class_item(item: &mut ClassSetItem) {
    match item {
        ClassSetItem::Perl(class) => *item = ClassSetItem::Bracketed(ascii_class(class)),
        ClassSetItem::Bracketed(class) => rewrite_class(&mut class.kind),
        ClassSetItem::Union(union) => union.items.iter_mut().for_each(rewrite_class_item),
        _ => {}
    }
}

/// The ASCII version of `class`, which is RE2's (so `\s` excludes `\v`).
fn ascii_class(class: &ast::ClassPerl) -> Box<ast::ClassBracketed> {
    let ast = parse_builtin(match class.kind {
        ast::ClassPerlKind::Digit => "[0-9]",
        ast::ClassPerlKind::Space => r"[\t\n\f\r ]",
        ast::ClassPerlKind::Word => "[0-9A-Za-z_]",
    });
    let Ast::ClassBracketed(ascii) = &ast else {
        unreachable!("a bracketed class");
    };
    Box::new(ast::ClassBracketed {
        span: class.span,
        negated: class.negated,
        kind: ascii.kind.clone(),
    })
}

fn parse_builtin(pattern: &str) -> Ast {
    ast::parse::Parser::new().parse(pattern).expect("valid")
}

/// What's wrong with an expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    /// An error parsing the expression.
    Ast(ast::ErrorKind),
    /// An error translating the parsed expression.
    Hir(hir::ErrorKind),
    /// The expression compiles to too large a program.
    Large,
    /// The engine can't be built for another reason.
    Internal,
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ErrorCode::Ast(kind) => kind.fmt(f),
            ErrorCode::Hir(kind) => kind.fmt(f),
            ErrorCode::Large => f.write_str("expression too large"),
            ErrorCode::Internal => f.write_str("internal error"),
        }
    }
}

/// An error in a regular expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxError {
    /// The kind of error.
    pub code: ErrorCode,
    /// The offending part of the expression.
    pub expr: String,
}

impl SyntaxError {
    /// An error with `code` about `expr`.
    pub fn new(code: ErrorCode, expr: &str) -> SyntaxError {
        SyntaxError {
            code,
            expr: expr.to_string(),
        }
    }
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "error parsing regexp: {}: `{}`", self.code, self.expr)
    }
}

impl std::error::Error for SyntaxError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals() {
        let some = |l: &str, fold| Some((l.to_string(), fold));
        for (pattern, want) in [
            ("foo", some("foo", false)),
            ("(?i)foo", some("FOO", true)),
            ("(?i)foo-18", some("FOO-18", true)),
            ("(?i)18", some("18", false)),
            ("(?i:f)oo", None),
            ("(?i)f.o", None),
            ("foo.*", None),
            ("^foo", None),
            ("f[o]o", some("foo", false)),
            ("(?i)K", some("K", true)),
            ("", None),
            ("\\x{fffd}x", None),
            ("(foo)", None),
            ("\\.", some(".", false)),
            ("(?i)é", some("É", true)),
            ("[aA]", some("A", true)),
            ("[ab]", None),
            ("(", None),
        ] {
            assert_eq!(parse_literal(pattern), want, "{pattern}");
        }
    }

    #[test]
    fn captures() {
        for (pattern, want) in [
            ("a", 0),
            ("(a)(?:b)(?P<c>c)", 2),
            ("((a)|b)*", 2),
            ("(a){0}(b){0}", 2),
        ] {
            assert_eq!(num_captures(pattern), Ok(want), "{pattern}");
        }
    }
}
