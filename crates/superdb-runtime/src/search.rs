//! Searching the strings of a BSUP column frame (Go's `runtime/search`).
//!
//! A scan's search filter (see [`crate::rungen::compile_search`]) is
//! true of the strings of a frame if any value of the frame might match
//! the scan's filter.  The BSUP reader skips a column frame whose strings
//! it's false of, without loading the frame's other data.

use memchr::memmem::Finder;

/// Go's `search.Expr`.
#[derive(Clone, Debug)]
pub enum SearchExpr {
    /// True if both are.
    And(Box<SearchExpr>, Box<SearchExpr>),
    /// True if either is.
    Or(Box<SearchExpr>, Box<SearchExpr>),
    /// True if a string contains the pattern.
    String(Finder<'static>),
    /// True if a string contains the pattern, which is ASCII and lower
    /// case, ignoring the case of ASCII letters (Go's `CaseFinder`).
    StringCase(Finder<'static>),
    /// True if a string contains any of the patterns.
    AnyString(Vec<Finder<'static>>),
}

impl SearchExpr {
    /// Go's `NewAndExpr`.
    pub fn and(left: SearchExpr, right: SearchExpr) -> SearchExpr {
        SearchExpr::And(Box::new(left), Box::new(right))
    }

    /// Go's `NewOrExpr`.
    pub fn or(left: SearchExpr, right: SearchExpr) -> SearchExpr {
        SearchExpr::Or(Box::new(left), Box::new(right))
    }

    /// Go's `NewExprForString`: true for text containing `pattern`, or
    /// `None` if `pattern` is too short to be worth a search.
    pub fn for_string(pattern: &[u8]) -> Option<SearchExpr> {
        if pattern.len() < 2 {
            return None; // very short patterns are unprofitable
        }
        Some(SearchExpr::String(Finder::new(pattern).into_owned()))
    }

    /// Go's `NewExprForStringCase`: true for text containing `pattern`,
    /// ignoring the case of ASCII letters, or `None` if `pattern` is too
    /// short or isn't ASCII (whose case this doesn't ignore).
    pub fn for_string_case(pattern: &[u8]) -> Option<SearchExpr> {
        if pattern.len() < 2 || !pattern.is_ascii() {
            return None;
        }
        let lower = pattern.to_ascii_lowercase();
        Some(SearchExpr::StringCase(Finder::new(&lower).into_owned()))
    }

    /// Go's `NewExprForAnyString`: true for text containing any of
    /// `patterns`, which may be short.
    pub fn for_any_string(patterns: &[String]) -> SearchExpr {
        SearchExpr::AnyString(
            patterns
                .iter()
                .map(|p| Finder::new(p.as_bytes()).into_owned())
                .collect(),
        )
    }

    /// Go's `Eval`: whether the expression is true of `bufs`.
    pub fn eval(&self, bufs: &[Vec<u8>]) -> bool {
        match self {
            SearchExpr::And(l, r) => l.eval(bufs) && r.eval(bufs),
            SearchExpr::Or(l, r) => l.eval(bufs) || r.eval(bufs),
            SearchExpr::String(f) => bufs.iter().any(|b| f.find(b).is_some()),
            SearchExpr::StringCase(f) => {
                let mut lower = Vec::new();
                bufs.iter().any(|b| {
                    lower.clear();
                    lower.extend(b.iter().map(u8::to_ascii_lowercase));
                    f.find(&lower).is_some()
                })
            }
            SearchExpr::AnyString(fs) => {
                bufs.iter().any(|b| fs.iter().any(|f| f.find(b).is_some()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bufs(ss: &[&str]) -> Vec<Vec<u8>> {
        ss.iter().map(|s| s.as_bytes().to_vec()).collect()
    }

    #[test]
    fn leaves() {
        let b = bufs(&["xxFoO18yy", "abc"]);
        assert!(SearchExpr::for_string(b"FoO18").unwrap().eval(&b));
        assert!(!SearchExpr::for_string(b"foo18").unwrap().eval(&b));
        assert!(SearchExpr::for_string_case(b"FOO18").unwrap().eval(&b));
        assert!(!SearchExpr::for_string_case(b"FOO19").unwrap().eval(&b));
        // Short and non-ASCII patterns aren't searched for.
        assert!(SearchExpr::for_string(b"a").is_none());
        assert!(SearchExpr::for_string_case("é1".as_bytes()).is_none());
        assert!(SearchExpr::for_any_string(&["q".into(), "c".into()]).eval(&b));
        assert!(!SearchExpr::for_any_string(&["q".into()]).eval(&b));
        // No strings: nothing matches.
        assert!(!SearchExpr::for_string(b"ab").unwrap().eval(&[]));
    }

    #[test]
    fn and_or() {
        let b = bufs(&["abc", "def"]);
        let t = || SearchExpr::for_string(b"ab").unwrap();
        let f = || SearchExpr::for_string(b"zz").unwrap();
        assert!(SearchExpr::and(t(), t()).eval(&b));
        assert!(!SearchExpr::and(t(), f()).eval(&b));
        assert!(SearchExpr::or(f(), t()).eval(&b));
        assert!(!SearchExpr::or(f(), f()).eval(&b));
    }
}
