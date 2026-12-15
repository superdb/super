//! Searching values for strings and search terms (Go's
//! `runtime/expr/search.go`), matching strings (Go's `stringMatch` in
//! `matcher.go`), and the string matchers of `matcher.go`.  Keyword
//! search ignores case as a regexp search does, which Go's doesn't quite
//! (see [`ContainsFoldMatcher`]).
//!
//! Go's `NewRegexpMatcher` avoids the regexp engine for a pattern that is
//! a literal, or a literal ignoring case, with substring searches that
//! give the same results as the engine.  Here the engine always runs (it
//! has its own literal fast paths), which gives the same results except
//! for a literal with a surrogate escape, which Go searches for as U+FFFD
//! (a Go bug; see port/DIVERGENCES.md).

use std::sync::Arc;

use superdb::{Type, Value};
use superdb_regexp::Regexp;
use superdb_vector::scode::Prefix;
use superdb_vector::types::{TypeView, view};
use superdb_vector::{
    APPLY_RIP_OPTIONS, APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Bool, Const, Kind, Null, StringVec,
    ip_value, or, pick, under, under_option, unwrap_view_or_const,
};

use super::compare::Compare;
use super::function::math::network::contains as net_contains;
use super::logic::flatten_bool;
use super::{BoxEval, CATCH_ALL, CATCH_OPTION, apply_all, catch};
use crate::context::Context;

/// Tests strings of a flat string vector: all of them if `index` is
/// `None`, and otherwise only the strings at the slots in `index`, in that
/// order (Go's `StringMatcher`).  The result has one value for each
/// string tested.
pub trait StringMatcher: Send {
    #[allow(missing_docs)]
    fn match_strings(&self, vec: &StringVec, index: Option<&[u32]>) -> Bool;
}

/// Applies `pred` to the bytes of each string a [`StringMatcher`] tests
/// (Go's loops over `matchLen` and `matchSlot`).
fn match_each(vec: &StringVec, index: Option<&[u32]>, mut pred: impl FnMut(&[u8]) -> bool) -> Bool {
    let n = index.map_or(vec.len(), |index| index.len() as u32);
    let mut out = Bool::new_false(n);
    let table = vec.table();
    for k in 0..n {
        let slot = index.map_or(k, |index| index[k as usize]);
        if pred(table.bytes(slot)) {
            out.bits.set(k);
        }
    }
    out
}

/// Go's `regexpMatcher` (what `NewRegexpMatcher` returns).
pub struct RegexpMatcher(pub Regexp);

impl StringMatcher for RegexpMatcher {
    fn match_strings(&self, vec: &StringVec, index: Option<&[u32]>) -> Bool {
        let n = index.map_or(vec.len(), |index| index.len() as u32);
        let mut out = Bool::new_false(n);
        for k in 0..n {
            let slot = index.map_or(k, |index| index[k as usize]);
            if self.0.is_match(&vec.value(slot)) {
                out.bits.set(k);
            }
        }
        out
    }
}

/// How a [`LiteralMatcher`] compares a string with its literal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiteralOp {
    /// The string contains the literal (Go's `containsMatcher`).
    Contains,
    /// The string is the literal (Go's `equalMatcher`).
    Equal,
    /// The string starts with the literal (Go's `prefixMatcher`).
    Prefix,
    /// The string ends with the literal (Go's `suffixMatcher`).
    Suffix,
}

/// Matches strings against a literal, byte for byte, as its [`LiteralOp`]
/// says (Go's `NewContainsMatcher`, `NewEqualMatcher`, `NewPrefixMatcher`
/// and `NewSuffixMatcher`).
pub struct LiteralMatcher {
    op: LiteralOp,
    lit: Vec<u8>,
}

impl LiteralMatcher {
    /// A matcher for strings that relate to `lit` as `op` says.
    pub fn new(op: LiteralOp, lit: &str) -> LiteralMatcher {
        LiteralMatcher {
            op,
            lit: lit.as_bytes().to_vec(),
        }
    }
}

impl StringMatcher for LiteralMatcher {
    fn match_strings(&self, vec: &StringVec, index: Option<&[u32]>) -> Bool {
        let lit = &self.lit[..];
        match self.op {
            LiteralOp::Contains => match_each(vec, index, |s| contains_bytes(s, lit)),
            LiteralOp::Equal => match_each(vec, index, |s| s == lit),
            LiteralOp::Prefix => match_each(vec, index, |s| s.starts_with(lit)),
            LiteralOp::Suffix => match_each(vec, index, |s| s.ends_with(lit)),
        }
    }
}

/// Go's `bytes.Contains`.
fn contains_bytes(s: &[u8], lit: &[u8]) -> bool {
    memchr::memmem::find(s, lit).is_some()
}

/// Matches strings containing a literal, ignoring case (Go's
/// `NewContainsFoldMatcher`, for keyword search).
///
/// A string matches if the regular expression `(?i)` followed by the
/// literal, quoted, matches it, i.e., if some run of its characters
/// equals the literal's under Unicode simple case folding.  So a keyword
/// search matches the same strings as a regexp search for the literal
/// ignoring case.  Go's matcher (`StringContainsFold`) compares runs of
/// the literal's length in bytes, so it misses case variants whose UTF-8
/// encodings have another length: `search k` misses the Kelvin sign and
/// `search s` the long s (a Go bug; see port/DIVERGENCES.md).
///
/// Both ways of matching take time linear in the length of the string,
/// whatever the literal.
pub struct ContainsFoldMatcher(Fold);

/// How a [`ContainsFoldMatcher`] finds its literal.
enum Fold {
    /// A literal whose characters have no case variants outside ASCII
    /// (e.g., no `k` or `s`): an ASCII case-insensitive search.
    Ascii(Vec<u8>),
    /// Any other literal: a search for its characters' case-fold orbits
    /// among those of the string's characters.
    Runes(FoldSearch),
}

impl ContainsFoldMatcher {
    /// A matcher for strings containing `lit`, ignoring case.
    pub fn new(lit: &str) -> ContainsFoldMatcher {
        let fold = if lit.bytes().all(|b| b.is_ascii() && !b"kKsS".contains(&b)) {
            Fold::Ascii(lit.to_ascii_lowercase().into_bytes())
        } else {
            Fold::Runes(FoldSearch::new(lit))
        };
        ContainsFoldMatcher(fold)
    }
}

impl StringMatcher for ContainsFoldMatcher {
    fn match_strings(&self, vec: &StringVec, index: Option<&[u32]>) -> Bool {
        match &self.0 {
            Fold::Ascii(lit) => {
                let finder = memchr::memmem::Finder::new(lit);
                let mut lower = Vec::new();
                match_each(vec, index, |s| {
                    lower.clear();
                    lower.extend(s.iter().map(u8::to_ascii_lowercase));
                    finder.find(&lower).is_some()
                })
            }
            Fold::Runes(f) => match_each(vec, index, |s| f.is_match(s, &mut 0)),
        }
    }
}

/// Go's `regexp.QuoteMeta`: `s` with its regexp metacharacters escaped.
#[cfg(test)]
fn quote_meta(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if "\\.+*?()|[]{}^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A Knuth-Morris-Pratt search for a literal's characters, ignoring case:
/// it compares the case-fold orbits of characters (see [`fold_class`]),
/// so a run of characters matches if each equals the literal's
/// corresponding character under simple case folding, which is what the
/// regexp `(?i)` followed by the quoted literal matches.  Each string's
/// characters are decoded once, as Go's regexps decode them (each invalid
/// byte is U+FFFD), and the search takes at most two steps a character.
struct FoldSearch {
    /// The fold classes of the literal's characters.
    pat: Vec<u32>,
    /// KMP's failure function: `fail[i]` is the length of the longest
    /// proper prefix of `pat[..=i]` that is also its suffix.
    fail: Vec<usize>,
}

impl FoldSearch {
    fn new(lit: &str) -> FoldSearch {
        let pat: Vec<u32> = lit.chars().map(|c| fold_class(u32::from(c))).collect();
        let mut fail = vec![0; pat.len()];
        let mut k = 0;
        for i in 1..pat.len() {
            while k > 0 && pat[i] != pat[k] {
                k = fail[k - 1];
            }
            if pat[i] == pat[k] {
                k += 1;
            }
            fail[i] = k;
        }
        FoldSearch { pat, fail }
    }

    /// Whether `s` contains the literal, ignoring case.  `steps` counts
    /// the comparisons of characters, for tests.
    fn is_match(&self, s: &[u8], steps: &mut usize) -> bool {
        if self.pat.is_empty() {
            return true;
        }
        let mut k = 0;
        let mut pos = 0;
        while pos < s.len() {
            let (r, n) = decode_rune(&s[pos..]);
            pos += n;
            let c = fold_class(r);
            loop {
                *steps += 1;
                if self.pat[k] == c {
                    k += 1;
                    break;
                }
                if k == 0 {
                    break;
                }
                k = self.fail[k - 1];
            }
            if k == self.pat.len() {
                return true;
            }
        }
        false
    }
}

/// The smallest code point in the simple case-fold orbit of `r` (Go's
/// `unicode.SimpleFold` orbit), so two runes are equal under simple case
/// folding exactly when their classes are equal.
fn fold_class(r: u32) -> u32 {
    if r < 0x80 {
        // An ASCII letter's orbit is its two cases, plus the Kelvin sign
        // for k and the long s for s, and the upper case is the smallest.
        return u32::from((r as u8).to_ascii_uppercase());
    }
    let mut min = r;
    let mut f = superdb_regexp::unicode::simple_fold(r);
    while f != r {
        min = min.min(f);
        f = superdb_regexp::unicode::simple_fold(f);
    }
    min
}

/// Go's `utf8.DecodeRune`: the rune at the start of `b` and its length in
/// bytes, or U+FFFD and 1 for an invalid encoding (`b` must not be empty).
fn decode_rune(b: &[u8]) -> (u32, usize) {
    let b0 = b[0];
    if b0 < 0x80 {
        return (u32::from(b0), 1);
    }
    // The length, the bits of the first byte, and the range of the
    // second byte, which excludes overlong encodings, surrogates and
    // runes past U+10FFFF.
    let (n, bits, lo, hi) = match b0 {
        0xc2..=0xdf => (2, b0 & 0x1f, 0x80, 0xbf),
        0xe0 => (3, b0 & 0x0f, 0xa0, 0xbf),
        0xe1..=0xec | 0xee..=0xef => (3, b0 & 0x0f, 0x80, 0xbf),
        0xed => (3, b0 & 0x0f, 0x80, 0x9f),
        0xf0 => (4, b0 & 0x07, 0x90, 0xbf),
        0xf1..=0xf3 => (4, b0 & 0x07, 0x80, 0xbf),
        0xf4 => (4, b0 & 0x07, 0x80, 0x8f),
        _ => return (0xfffd, 1),
    };
    if b.len() < n || !(lo..=hi).contains(&b[1]) || b[2..n].iter().any(|&c| c & 0xc0 != 0x80) {
        return (0xfffd, 1);
    }
    let r = b[1..n]
        .iter()
        .fold(u32::from(bits), |r, &c| (r << 6) | u32::from(c & 0x3f));
    (r, n)
}

/// Go's `matchStrings`: applies `m` to `vec`, which must be a vector of
/// strings, testing each value of a dictionary or constant once.
fn match_strings(m: &dyn StringMatcher, vec: &Any) -> Bool {
    match vec {
        Any::String(s) => m.match_strings(s, None),
        Any::View(v) => match &v.any {
            Any::String(s) => m.match_strings(s, Some(&v.index)),
            any => match_strings(m, &pick(any, &v.index)),
        },
        Any::Const(c) => {
            if match_strings(m, &c.any).is_set(0) {
                Bool::new_true(vec.len())
            } else {
                Bool::new_false(vec.len())
            }
        }
        Any::Dict(d) => {
            let vals = match_strings(m, &d.any);
            let mut out = Bool::new_false(vec.len());
            for (i, &k) in d.index.iter().enumerate() {
                if vals.is_set(u32::from(k)) {
                    out.bits.set(i as u32);
                }
            }
            out
        }
        // Go panics on any other vector.
        _ => Bool::new_false(vec.len()),
    }
}

/// True for values containing a string that a matcher matches, looking
/// into records, arrays, sets, maps, errors, and options (Go's `search`).
/// For a search term, `term` tests the values that aren't strings.
pub struct Search {
    sctx: superdb::Context,
    m: Box<dyn StringMatcher>,
    term: Option<TermValue>,
    e: BoxEval,
}

impl Search {
    /// Go's `NewSearch`: searches the values of `e` for strings that `m`
    /// matches.
    pub fn new(sctx: &superdb::Context, m: Box<dyn StringMatcher>, e: BoxEval) -> Search {
        Search {
            sctx: sctx.clone(),
            m,
            term: None,
            e,
        }
    }

    /// Go's `NewTermSearch`: searches the values of `e` for a search term
    /// whose text is `text` and whose value is `val`, which isn't a
    /// string.  It matches strings containing `text` (ignoring case), IP
    /// addresses in `val` if `val` is a network, and values equal to
    /// `val`.
    pub fn new_term(rctx: &Arc<Context>, text: &str, val: Value, e: BoxEval) -> Search {
        let net = match &val {
            Value::Net(ip, bits) => Some((*ip, *bits)),
            _ => None,
        };
        let term = TermValue {
            sctx: rctx.sctx.clone(),
            val,
            net,
            eq: Compare::new_lenient(rctx, "=="),
        };
        Search {
            sctx: rctx.sctx.clone(),
            m: Box::new(ContainsFoldMatcher::new(text)),
            term: Some(term),
            e,
        }
    }

    fn apply_eval(&mut self, vec: Any) -> Any {
        apply_all(
            APPLY_RIP_SUPERS | APPLY_RIP_UNIONS | APPLY_RIP_OPTIONS,
            |vecs| superdb_vector::stack::grow(|| self.eval_one(&vecs[0])),
            vec![vec],
        )
    }

    fn eval_one(&mut self, vec: &Any) -> Any {
        let vec = under(vec);
        // Search doesn't defuse so check for missings (and none never
        // matches a search).
        if matches!(vec.kind(), Kind::Missing | Kind::None) {
            return Bool::new_false(vec.len()).into();
        }
        let typ = vec.typ();
        if let TypeView::Primitive(_) = view(&typ) {
            if typ == Type::STRING {
                return match_strings(self.m.as_ref(), vec).into();
            }
            if let Some(term) = &mut self.term {
                return term.match_vec(vec);
            }
            return Bool::new_false(vec.len()).into();
        }
        let n = vec.len();
        let (vec, index) = unwrap_view_or_const(vec);
        let picked = |v: &Any| match &index {
            Some(index) => pick(v, index),
            None => v.clone(),
        };
        match vec {
            Any::Record(r) => {
                let mut out = Bool::new_false(n);
                for f in &r.fields {
                    let vec2 = self.apply_eval(picked(f));
                    if vec2.kind() != Kind::Null {
                        out = or(&out, &flatten_bool(&vec2));
                    }
                }
                out.into()
            }
            Any::Array(a) => self
                .eval_for_list(&a.values, &a.offsets, index.as_deref(), n)
                .into(),
            Any::Set(s) => self
                .eval_for_list(&s.values, &s.offsets, index.as_deref(), n)
                .into(),
            Any::Map(m) => or(
                &self.eval_for_list(&m.keys, &m.offsets, index.as_deref(), n),
                &self.eval_for_list(&m.values, &m.offsets, index.as_deref(), n),
            )
            .into(),
            // Go searches all of the values of an error or option even if
            // a view selects some of them, giving a result of the wrong
            // length; here only the selected values are searched.
            Any::Error(e) => self.apply_eval(picked(&e.vals)),
            Any::Option(o) => {
                if let Any::None(none) = &o.any {
                    return Bool::new_false(none.len()).into();
                }
                self.apply_eval(picked(&o.any))
            }
            // Enums, and anything Go would panic on.
            _ => Bool::new_false(n).into(),
        }
    }

    /// Go's `evalForList`: searches the elements of lists once and
    /// returns, for each list, whether any of its elements matched.
    fn eval_for_list(&mut self, vec: &Any, offsets: &[u32], index: Option<&[u32]>, n: u32) -> Bool {
        let inner = flatten_bool(&self.apply_eval(vec.clone()));
        let mut out = Bool::new_false(n);
        for j in 0..n {
            let idx = index.map_or(j, |index| index[j as usize]) as usize;
            if (offsets[idx]..offsets[idx + 1]).any(|k| inner.is_set(k)) {
                out.bits.set(j);
            }
        }
        out
    }
}

impl super::Evaluator for Search {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.e.eval(this);
        apply_all(
            APPLY_RIP_SUPERS | APPLY_RIP_UNIONS,
            |vecs| {
                if let Some(out) = catch(&self.sctx, CATCH_ALL & !CATCH_OPTION, &vecs[0], "search")
                {
                    return out;
                }
                self.apply_eval(vecs[0].clone())
            },
            vec![vec],
        )
    }
}

/// Tests values that aren't strings for a search term (Go's `termValue`).
struct TermValue {
    sctx: superdb::Context,
    val: Value,
    /// The term's network, if its value is a net.
    net: Option<Prefix>,
    eq: Compare,
}

impl TermValue {
    /// Go's `termValue.match`.
    fn match_vec(&mut self, vec: &Any) -> Any {
        if let Some(net) = self.net.as_ref().filter(|_| vec.kind() == Kind::Ip) {
            let mut out = Bool::new_false(vec.len());
            for i in 0..vec.len() {
                if net_contains(net, &ip_value(vec, i)) {
                    out.bits.set(i);
                }
            }
            return out.into();
        }
        if matches!(self.val, Value::Null) {
            return Null::new(vec.len()).into();
        }
        let val = Const::from_super_value(&self.sctx, &self.val, vec.len());
        self.eq.compare(vec, &val.into())
    }
}

/// True for strings that a matcher matches (Go's `stringMatch`).  Unlike
/// [`Search`], it doesn't look into other values.
pub struct StringMatch {
    sctx: superdb::Context,
    name: String,
    m: Box<dyn StringMatcher>,
    e: BoxEval,
}

impl StringMatch {
    /// Go's `NewStringMatch`: matches the strings of `e` with `m`, where
    /// `name` identifies the operation in errors.
    pub fn new(
        sctx: &superdb::Context,
        name: &str,
        m: Box<dyn StringMatcher>,
        e: BoxEval,
    ) -> StringMatch {
        StringMatch {
            sctx: sctx.clone(),
            name: name.to_string(),
            m,
            e,
        }
    }

    fn apply(&self, vec: Any) -> Any {
        apply_all(
            APPLY_RIP_UNIONS | APPLY_RIP_SUPERS | APPLY_RIP_OPTIONS,
            |vecs| superdb_vector::stack::grow(|| self.eval_one(&vecs[0])),
            vec![vec],
        )
    }

    fn eval_one(&self, vec: &Any) -> Any {
        // Catch per type, after apply has split up any dynamic vector, so
        // a null or error in mixed-type input is caught like one in
        // uniform input.
        if let Some(out) = catch(&self.sctx, CATCH_ALL & !CATCH_OPTION, vec, &self.name) {
            return out;
        }
        let vec = under(vec);
        match vec.kind() {
            Kind::String => match_strings(self.m.as_ref(), vec).into(),
            Kind::Option => {
                // Match the string in a some.  A none matches nothing.
                // (apply has ripped the option, so it's all some or all
                // none.)
                let opt = under_option(vec);
                if let Any::None(_) = &opt.any {
                    return Bool::new_false(vec.len()).into();
                }
                self.apply(opt.any.clone())
            }
            _ => Const::new_bool(false, vec.len()).into(),
        }
    }
}

impl super::Evaluator for StringMatch {
    fn eval(&mut self, this: &Any) -> Any {
        let vec = self.e.eval(this);
        self.apply(vec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The strings of `strs` that `m` matches.
    fn matches(m: &dyn StringMatcher, strs: &[&[u8]]) -> Vec<bool> {
        let mut table = superdb_vector::BytesTable::default();
        for s in strs {
            table.append(s);
        }
        let v = StringVec::new(table);
        let out = m.match_strings(&v, None);
        (0..v.len()).map(|i| out.is_set(i)).collect()
    }

    /// Keyword search matches case variants of any length (unlike Go's,
    /// which misses the ones whose encodings have another length).
    #[test]
    fn contains_fold_matches_case_variants() {
        let strs: &[&[u8]] = &[
            b"xky",
            b"XKY",
            "x\u{212a}y".as_bytes(),
            "\u{17f}".as_bytes(),
            b"S",
            "\u{1e9e}".as_bytes(),
            "\u{df}".as_bytes(),
            "\u{3c3}\u{3c2}".as_bytes(),
            b"\xffk",
            b"",
        ];
        let m = |lit: &str| matches(&ContainsFoldMatcher::new(lit), strs);
        let t = true;
        let f = false;
        assert_eq!(m("k"), [t, t, t, f, f, f, f, f, t, f]);
        assert_eq!(m("xKy"), [t, t, t, f, f, f, f, f, f, f]);
        assert_eq!(m("s"), [f, f, f, t, t, f, f, f, f, f]);
        assert_eq!(m("ß"), [f, f, f, f, f, t, t, f, f, f]);
        assert_eq!(m("ΣΣ"), [f, f, f, f, f, f, f, t, f, f]);
        assert_eq!(m("y"), [t, t, t, f, f, f, f, f, f, f]);
        assert_eq!(m(""), [t; 10]);
        // An invalid byte reads as U+FFFD.
        assert_eq!(m("\u{fffd}k"), [f, f, f, f, f, f, f, f, t, f]);
    }

    /// Both ways of matching agree with the regexp engine.
    #[test]
    fn contains_fold_paths_agree() {
        let alphabet = [
            "a", "A", "k", "K", "\u{212a}", "s", "S", "\u{17f}", "\u{df}", "\u{1e9e}", "\u{3a3}",
            "\u{3c3}", "\u{3c2}", "\u{130}", "i", "\u{fffd}", ".",
        ];
        let mut seed = 0x9e3779b97f4a7c15_u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..2000 {
            let lit: String = (0..1 + next(5))
                .map(|_| alphabet[next(alphabet.len())])
                .collect();
            let mut strs: Vec<Vec<u8>> = Vec::new();
            for _ in 0..20 {
                let mut s: Vec<u8> = (0..next(12))
                    .flat_map(|_| alphabet[next(alphabet.len())].bytes())
                    .collect();
                if next(4) == 0 {
                    s.insert(next(s.len() + 1), 0xff);
                }
                strs.push(s);
            }
            let strs: Vec<&[u8]> = strs.iter().map(|s| &s[..]).collect();
            let regexp = Regexp::compile(&format!("(?i){}", quote_meta(&lit))).unwrap();
            let want = matches(&RegexpMatcher(regexp), &strs);
            let runes = ContainsFoldMatcher(Fold::Runes(FoldSearch::new(&lit)));
            assert_eq!(matches(&runes, &strs), want, "{lit:?} on {strs:?}");
            assert_eq!(
                matches(&ContainsFoldMatcher::new(&lit), &strs),
                want,
                "{lit:?}"
            );
        }
    }

    /// Long literals with case variants of another length, which the
    /// regexp engine searches in time proportional to the product of the
    /// lengths: the matches are pinned, and agree with the engine's.
    #[test]
    fn contains_fold_long_literals() {
        let lit = format!("{}k", "s".repeat(2000));
        let long_s = format!("x{}\u{212a}y", "\u{17f}".repeat(2000));
        let mixed = format!("{}{}K", "S".repeat(1000), "\u{17f}".repeat(1000));
        let near = format!("{}k", "s".repeat(1999)).repeat(3);
        let short = format!("{}k", "s".repeat(1999));
        let strs: &[&[u8]] = &[
            long_s.as_bytes(),
            mixed.as_bytes(),
            near.as_bytes(),
            short.as_bytes(),
            b"",
        ];
        let got = matches(&ContainsFoldMatcher::new(&lit), strs);
        assert_eq!(got, [true, true, false, false, false]);
        let regexp = Regexp::compile(&format!("(?i){}", quote_meta(&lit))).unwrap();
        assert_eq!(matches(&RegexpMatcher(regexp), strs), got);
        // A periodic literal, which exercises the failure function.
        let lit = "s\u{17f}s\u{17f}k";
        let strs: &[&[u8]] = &[
            "SSSSK".as_bytes(),
            "s\u{17f}s\u{17f}s\u{17f}K".as_bytes(),
            "s\u{17f}s\u{17f}\u{17f}k".as_bytes(),
            "ssssk".as_bytes(),
            "sssk".as_bytes(),
        ];
        let got = matches(&ContainsFoldMatcher::new(lit), strs);
        assert_eq!(got, [true, true, true, true, false]);
    }

    /// The search takes at most two comparisons a character of the string,
    /// whatever the literal (a check against quadratic time that doesn't
    /// depend on timing).
    #[test]
    fn contains_fold_is_linear() {
        let cases = [
            (
                format!("{}k", "s".repeat(2000)),
                format!("{}k", "s".repeat(1999)).repeat(500),
            ),
            (format!("{}k", "s".repeat(20000)), "s".repeat(1_000_000)),
            (
                format!("{}k", "\u{17f}".repeat(2000)),
                "S".repeat(1_000_000),
            ),
            (
                "s\u{17f}s\u{17f}k".to_string(),
                "s\u{17f}s\u{17f}s".repeat(100_000),
            ),
        ];
        for (lit, s) in &cases {
            let f = FoldSearch::new(lit);
            let mut steps = 0;
            assert!(!f.is_match(s.as_bytes(), &mut steps));
            let n = s.chars().count();
            assert!(steps <= 2 * n, "{steps} steps for {n} characters");
        }
    }

    /// decode_rune reads runes as Go's utf8.DecodeRune does.
    #[test]
    fn decode_rune_matches_go() {
        for r in (0..0x11_0000).filter_map(char::from_u32) {
            let mut buf = [0; 4];
            let s = r.encode_utf8(&mut buf);
            assert_eq!(decode_rune(s.as_bytes()), (u32::from(r), s.len()));
        }
        let invalid: &[&[u8]] = &[
            b"\x80",
            b"\xc0\x80",
            b"\xc1\xbf",
            b"\xe0\x80\x80",
            b"\xed\xa0\x80",
            b"\xf0\x80\x80\x80",
            b"\xf4\x90\x80\x80",
            b"\xf5\x80\x80\x80",
            b"\xe2\x84",
            b"\xe2\x28\xaa",
            b"\xff",
        ];
        for b in invalid {
            assert_eq!(decode_rune(b), (0xfffd, 1), "{b:?}");
        }
    }

    #[test]
    fn literal_matchers() {
        let mut v = StringVec::new_empty(3);
        for s in ["foo", "xfoo", "foox"] {
            v.append(s);
        }
        let bits = |m: &dyn StringMatcher, index: Option<&[u32]>| {
            let out = m.match_strings(&v, index);
            let n = index.map_or(v.len(), |index| index.len() as u32);
            (0..n).map(|i| out.is_set(i)).collect::<Vec<_>>()
        };
        let m = |op| LiteralMatcher::new(op, "foo");
        assert_eq!(bits(&m(LiteralOp::Equal), None), [true, false, false]);
        assert_eq!(bits(&m(LiteralOp::Prefix), None), [true, false, true]);
        assert_eq!(bits(&m(LiteralOp::Suffix), None), [true, true, false]);
        assert_eq!(bits(&m(LiteralOp::Contains), None), [true, true, true]);
        assert_eq!(bits(&m(LiteralOp::Suffix), Some(&[2, 1])), [false, true]);
        let fold = ContainsFoldMatcher::new("FOOX");
        assert_eq!(bits(&fold, None), [false, false, true]);
    }
}
