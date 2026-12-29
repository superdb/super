//! Rewriting simple regular expression matches as string matches.
//!
//! Go: `compiler/optimizer/stringmatch.go`.

use superdb_dag::{Expr, Main, StringMatchExpr};

use super::walk::{ExprFn, walk_main};
use superdb_regexp::syntax::{self, Dot, Extractor, Hir, HirKind, Look};

/// Replaces each `RegexpMatchExpr` in `main` whose pattern is a literal
/// that the string must equal, start with, end with, or contain with a
/// `StringMatchExpr`, which is cheaper than running a regexp and which the
/// pruner understands.  SQL LIKE patterns such as 'abc', 'abc%', and
/// '%abc%' all qualify.
pub(super) fn rewrite_string_matches(main: &mut Main) {
    walk_main(
        main,
        &mut ExprFn(|e: &mut Expr| {
            let Expr::RegexpMatchExpr(m) = e else {
                return;
            };
            let Some((op, literal)) = string_match_of(&m.pattern) else {
                return;
            };
            *e = StringMatchExpr {
                op: op.to_string(),
                literal,
                expr: m.expr.take(),
            }
            .into();
        }),
    );
}

/// Returns the operation ("equal", "prefix", "suffix", or "contains") and
/// literal equivalent to matching the regular expression `pattern`, if
/// there is one.  Patterns of the forms lit, ^lit, lit$, and ^lit$
/// qualify, as do those with .* before or after lit.  lit can't ignore case
/// or contain U+FFFD, which the regexp engine matches against invalid
/// UTF-8.
fn string_match_of(pattern: &str) -> Option<(&'static str, String)> {
    let re = syntax::parse(pattern)?;
    let mut subs: &[Hir] = match re.kind() {
        HirKind::Literal(_) => std::slice::from_ref(&re),
        HirKind::Concat(subs) => subs,
        _ => return None,
    };
    // An unanchored .* matches the empty string, so it doesn't matter.  An
    // anchored one cancels the anchor if . matches every character.
    let mut begin = false;
    let mut end = false;
    if subs.first().is_some_and(|s| is_look(s, Look::Start)) {
        begin = true;
        subs = &subs[1..];
        if subs.first().is_some_and(|s| is_any_star(s, true)) {
            begin = false;
            subs = &subs[1..];
        }
    } else if subs.first().is_some_and(|s| is_any_star(s, false)) {
        subs = &subs[1..];
    }
    if subs.last().is_some_and(|s| is_look(s, Look::End)) {
        end = true;
        subs = &subs[..subs.len() - 1];
        if subs.last().is_some_and(|s| is_any_star(s, true)) {
            end = false;
            subs = &subs[..subs.len() - 1];
        }
    } else if subs.last().is_some_and(|s| is_any_star(s, false)) {
        subs = &subs[..subs.len() - 1];
    }
    let [lit] = subs else {
        return None;
    };
    let lit = literal(lit)?;
    let op = match (begin, end) {
        // XXX This could be == if a match of a value that isn't a string
        // were a type mismatch, as a comparison is, rather than false.
        (true, true) => "equal",
        (true, false) => "prefix",
        (false, true) => "suffix",
        (false, false) => "contains",
    };
    Some((op, lit))
}

fn is_look(re: &Hir, look: Look) -> bool {
    matches!(re.kind(), HirKind::Look(l) if *l == look)
}

/// Reports whether `re` is .*, where . must match newline if `nl` is true.
fn is_any_star(re: &Hir, nl: bool) -> bool {
    let HirKind::Repetition(rep) = re.kind() else {
        return false;
    };
    (rep.min, rep.max) == (0, None)
        && (*rep.sub == Hir::dot(Dot::AnyChar) || !nl && *rep.sub == Hir::dot(Dot::AnyCharExceptLF))
}

/// The string that `re` matches if it's a literal without U+FFFD.
fn literal(re: &Hir) -> Option<String> {
    let HirKind::Literal(lit) = re.kind() else {
        return None;
    };
    let s = std::str::from_utf8(&lit.0).ok()?;
    (!s.contains(char::REPLACEMENT_CHARACTER)).then(|| s.to_string())
}

/// Go's `regexpPrefix`: the prefix of the regular expression `s` (if one
/// exists) only if the regular expression matches the beginning of a
/// string.
pub(super) fn regexp_prefix(s: &str) -> String {
    let Some(re) = syntax::parse(s) else {
        return String::new();
    };
    if !re.properties().look_set_prefix().contains(Look::Start) {
        return String::new();
    }
    let seq = Extractor::new().extract(&re);
    let prefix = seq.longest_common_prefix().unwrap_or_default();
    // The prefix may end inside a character.
    let prefix = prefix.utf8_chunks().next().map_or("", |c| c.valid());
    // The regexp matches U+FFFD against any invalid UTF-8 byte, so a prefix
    // containing it doesn't bound the matching strings.
    let prefix = prefix.split(char::REPLACEMENT_CHARACTER).next();
    prefix.unwrap_or_default().to_string()
}

#[cfg(test)]
mod tests {
    use super::{regexp_prefix, string_match_of};

    #[test]
    fn literals_become_string_matches() {
        assert_eq!(string_match_of("ab"), Some(("contains", "ab".into())));
        assert_eq!(string_match_of("^ab$"), Some(("equal", "ab".into())));
        assert_eq!(string_match_of("(?i)ab"), None);
    }

    #[test]
    fn any_star() {
        for (pattern, want) in [
            ("^ab.*", Some("prefix")),
            ("^.*ab", None),
            ("(?s)^.*ab", Some("contains")),
            ("(?s)^.*?ab$", Some("suffix")),
            ("^.+ab", None),
            ("^.{0,3}ab", None),
            ("\u{FFFD}", None),
        ] {
            let got = string_match_of(pattern).map(|(op, _)| op);
            assert_eq!(got, want, "{pattern}");
        }
    }

    #[test]
    fn prefixes() {
        for (pattern, want) in [
            ("^abc", "abc"),
            ("^ab+c", "ab"),
            ("^(?:foo|foobar|foobaz)", "foo"),
            ("^ab|^ac", "a"),
            ("^(?:aé|aè)", "a"),
            ("^ab\u{FFFD}c", "ab"),
            ("(?m)^ab", ""),
            ("^ab|ac", ""),
            ("^*ab", ""),
            ("^a*b", ""),
            ("(?i)^ab", ""),
            ("ab", ""),
            ("^", ""),
        ] {
            assert_eq!(regexp_prefix(pattern), want, "{pattern}");
        }
    }
}
