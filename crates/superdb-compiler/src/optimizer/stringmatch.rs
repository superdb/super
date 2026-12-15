//! Rewriting simple regular expression matches as string matches.
//!
//! Go: `compiler/optimizer/stringmatch.go`.

use superdb_dag::{Expr, Main, StringMatchExpr};

use super::walk::{ExprFn, walk_main};
use superdb_regexp::syntax::{self, Node};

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
/// UTF-8, or a surrogate, which the regexp engine never matches.
fn string_match_of(pattern: &str) -> Option<(&'static str, String)> {
    let re = syntax::parse(pattern)?;
    let mut subs: &[Node] = match &re {
        Node::Literal { .. } => std::slice::from_ref(&re),
        Node::Concat(subs) => subs,
        _ => return None,
    };
    // An unanchored .* matches the empty string, so it doesn't matter.  An
    // anchored one cancels the anchor if . matches every character.
    let mut begin = false;
    let mut end = false;
    if let Some(Node::BeginText) = subs.first() {
        begin = true;
        subs = &subs[1..];
        if subs.first().is_some_and(|s| is_any_star(s, true)) {
            begin = false;
            subs = &subs[1..];
        }
    } else if subs.first().is_some_and(|s| is_any_star(s, false)) {
        subs = &subs[1..];
    }
    if let Some(Node::EndText) = subs.last() {
        end = true;
        subs = &subs[..subs.len() - 1];
        if subs.last().is_some_and(|s| is_any_star(s, true)) {
            end = false;
            subs = &subs[..subs.len() - 1];
        }
    } else if subs.last().is_some_and(|s| is_any_star(s, false)) {
        subs = &subs[..subs.len() - 1];
    }
    let [Node::Literal { runes, fold: false }] = subs else {
        return None;
    };
    // Go also rewrites a literal with a surrogate escape (e.g.,
    // `\x{D800}`), which matches nothing, as a match of U+FFFD, which Go's
    // string conversion makes of the surrogate (a Go bug; see
    // port/DIVERGENCES.md).
    if runes
        .iter()
        .any(|&r| r == 0xFFFD || (0xD800..=0xDFFF).contains(&r))
    {
        return None;
    }
    let op = match (begin, end) {
        // XXX This could be == if a match of a value that isn't a string
        // were a type mismatch, as a comparison is, rather than false.
        (true, true) => "equal",
        (true, false) => "prefix",
        (false, true) => "suffix",
        (false, false) => "contains",
    };
    Some((op, runes_string(runes)))
}

/// Reports whether `re` is .*, where . must match newline if `nl` is true.
fn is_any_star(re: &Node, nl: bool) -> bool {
    let Node::Star(sub, _) = re else {
        return false;
    };
    match **sub {
        Node::AnyChar { nl: true } => true,
        Node::AnyChar { nl: false } => !nl,
        _ => false,
    }
}

/// Go's `regexpPrefix`: the prefix of the regular expression `s` (if one
/// exists) only if the regular expression matches the beginning of a
/// string.
pub(super) fn regexp_prefix(s: &str) -> String {
    let Some(Node::Concat(subs)) = syntax::parse(s) else {
        return String::new();
    };
    match subs.as_slice() {
        // The regexp matches U+FFFD against any invalid UTF-8 byte, so a
        // prefix containing it doesn't bound the matching strings.
        [Node::BeginText, Node::Literal { runes, fold: false }, ..] if !runes.contains(&0xFFFD) => {
            runes_string(runes)
        }
        _ => String::new(),
    }
}

/// Go's `string(runes)`, which writes U+FFFD for a surrogate.
fn runes_string(runes: &[i32]) -> String {
    runes
        .iter()
        .map(|&r| char::from_u32(r as u32).unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::string_match_of;

    #[test]
    fn literals_become_string_matches() {
        assert_eq!(string_match_of("ab"), Some(("contains", "ab".into())));
        assert_eq!(string_match_of("^ab$"), Some(("equal", "ab".into())));
        assert_eq!(string_match_of("(?i)ab"), None);
    }

    /// A surrogate matches nothing, so it isn't a match of U+FFFD, as Go
    /// makes it (port/DIVERGENCES.md).
    #[test]
    fn surrogates_stay_regexps() {
        assert_eq!(string_match_of(r"\x{D800}"), None);
        assert_eq!(string_match_of(r"^a\x{DFFF}"), None);
        assert_eq!(string_match_of("\u{FFFD}"), None);
    }
}
