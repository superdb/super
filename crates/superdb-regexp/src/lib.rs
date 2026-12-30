//! Go's regular expressions (the `regexp`, `regexp/syntax` and `unicode`
//! packages, RE2 syntax), shared by the compiler, which checks patterns
//! and looks at their shape with [`syntax`], and the runtime, which
//! matches with [`Regexp`] on the `regex-automata` crate.
//!
//! Go's syntax and the regex crates' differ in places, so a pattern is
//! parsed as Go's `regexp/syntax` parser parses it, reporting the errors
//! Go reports (code and offending text), and translated into the
//! `regex-syntax` crate's high-level IR, which `regex-automata`'s meta
//! regex engine (the engine behind the `regex` crate) compiles; see
//! [`syntax`].  Its classes and case folding come from the ICU4X crates,
//! by way of [`unicode`].
//!
//! Matching semantics (leftmost-first, submatches, empty matches in
//! `ReplaceAll`) are the same.  Groups are extracted from a match's span
//! only when they're needed, by engines whose memory is bounded as Go's
//! is (see [`Regexp`]).  Go's limits on nesting (`expression nests too
//! deeply`) and size (`expression too large`) are Go's parser's.  The meta
//! engine's NFA is over bytes, so a Unicode class costs it hundreds of
//! states and a `.` about ten where each costs Go one instruction;
//! patterns that Go accepts can exceed [`NFA_SIZE_LIMIT`] (see
//! port/DIVERGENCES.md).

use std::rc::Rc;
use std::sync::Arc;

use regex_automata::nfa::thompson::WhichCaptures;
use regex_automata::nfa::thompson::backtrack::BoundedBacktracker;
use regex_automata::nfa::thompson::{self, NFA, State};
use regex_automata::util::primitives::{NonMaxUsize, StateID};
use regex_automata::{Anchored, Input, meta};

pub mod syntax;
pub mod unicode;

use syntax::translate;
pub use syntax::{ErrorCode, SyntaxError};

/// The limit on the size of the meta engine's NFA, in bytes of heap (the
/// `regex` crate's `size_limit`).  Peak memory while compiling is a few
/// times this.  Go's own limits (Go's `maxSize` and `maxRunes`) are
/// checked first, so this only rejects patterns Go accepts: long literal
/// strings and many classes or `.`s.
pub const NFA_SIZE_LIMIT: usize = 256 << 20;

/// A compiled Go regular expression (Go's `regexp.Regexp`).
///
/// Matches are found by a meta regex compiled without the explicit
/// capture groups, and groups are extracted from each match's span only
/// when they're needed, as Go's `ReplaceAllString` extracts them only for
/// a replacement with a `$`.  The meta engine's own capture search
/// allocates a table of NFA states times capture slots, which for a
/// pattern like `()` repeated a million times is terabytes; see
/// [`Groups`].
#[derive(Clone, Debug)]
pub struct Regexp {
    re: meta::Regex,
    /// The engines that extract groups, if there are any.
    groups: Option<Arc<Groups>>,
    expr: String,
    /// The name of each capture group, "" for an unnamed one, with the
    /// whole match (group 0) first (Go's `SubexpNames`).
    names: Vec<String>,
    /// Whether the pattern can match the empty string (see
    /// [`Regexp::is_match`]).
    empty: bool,
}

/// The start and end of a match and of each group, or `None` for a group
/// that didn't participate.
type Submatches = Vec<Option<(usize, usize)>>;

impl Regexp {
    /// Go's `regexp.Compile`.
    pub fn compile(expr: &str) -> Result<Regexp, SyntaxError> {
        let t = translate(expr)?;
        let size_err = |large: bool| {
            let code = if large {
                ErrorCode::Large
            } else {
                ErrorCode::InternalError
            };
            SyntaxError::new(code, expr)
        };
        // The NFA compiler recurses on the nesting of the expression,
        // which Go limits to about 1000 levels.
        let groups = if t.names.len() > 1 {
            let nfa = stacker::grow(64 << 20, || {
                thompson::Compiler::new()
                    .configure(
                        thompson::Config::new()
                            .utf8(true)
                            .shrink(false)
                            .nfa_size_limit(Some(NFA_SIZE_LIMIT))
                            .which_captures(WhichCaptures::All),
                    )
                    .build_from_hir(&t.hir)
                    .map_err(|err| size_err(err.size_limit().is_some()))
            })?;
            let backtrack =
                BoundedBacktracker::new_from_nfa(nfa.clone()).map_err(|_| size_err(false))?;
            Some(Arc::new(Groups { nfa, backtrack }))
        } else {
            None
        };
        // As the regex crate configures the meta engine for a &str.
        let config = meta::Config::new()
            .match_kind(regex_automata::MatchKind::LeftmostFirst)
            .utf8_empty(true)
            .nfa_size_limit(Some(NFA_SIZE_LIMIT))
            .hybrid_cache_capacity(2 << 20)
            .which_captures(WhichCaptures::Implicit);
        let empty = t.hir.properties().minimum_len() == Some(0);
        let re = stacker::grow(64 << 20, || {
            meta::Builder::new()
                .configure(config)
                .build_from_hir(&t.hir)
                .map_err(|err| size_err(err.size_limit().is_some()))
        })?;
        Ok(Regexp {
            re,
            groups,
            expr: expr.to_string(),
            names: t.names,
            empty,
        })
    }

    /// The source text (Go's `String`).
    pub fn as_str(&self) -> &str {
        &self.expr
    }

    /// The number of capture groups (Go's `NumSubexp`).
    pub fn num_subexp(&self) -> usize {
        self.names.len() - 1
    }

    /// Go's `FindAllStringIndex`: the start and end of each successive
    /// match.
    pub fn find_all(&self, s: &str) -> Vec<(usize, usize)> {
        self.re.find_iter(s).map(|m| (m.start(), m.end())).collect()
    }

    /// Go's `MatchString`.
    pub fn is_match(&self, s: &str) -> bool {
        // The meta engine's is_match (regex-automata 0.4.19, and the regex
        // crate's) misses a match when it first finds an empty match that
        // splits a character and so doesn't count: `ſ|(?-u:\B)` on "sſS",
        // where \B holds between ſ's two bytes, finds ſ but doesn't match.
        // Its find gets it right, but find runs to the end of the match
        // (all of a 10 MB string for `(?s).*`), so it's asked only when
        // is_match says no to a pattern that can match empty.
        self.re.is_match(s) || self.empty && self.find_fallback(s)
    }

    /// The fallback of [`Regexp::is_match`].
    fn find_fallback(&self, s: &str) -> bool {
        #[cfg(test)]
        tests::FALLBACKS.with(|n| n.set(n.get() + 1));
        self.re.find(s).is_some()
    }

    /// Finds the groups of the match of `s` at `start..end`, in
    /// `scratch`, whose [`Scratch::group`] then gives each one.
    fn submatches(&self, scratch: &mut Scratch, s: &str, start: usize, end: usize) {
        scratch.span = (start, end);
        if let Some(groups) = &self.groups {
            groups.slots(scratch, s.as_bytes(), start, end);
        }
    }

    /// Go's `FindStringSubmatchIndex`: the start and end of the match and
    /// of each group, or `None` for a group that didn't participate, or
    /// `None` if there's no match.
    pub fn find_submatch_index(&self, s: &str) -> Option<Submatches> {
        let m = self.re.find(s)?;
        let mut scratch = Scratch::default();
        self.submatches(&mut scratch, s, m.start(), m.end());
        Some((0..self.names.len()).map(|i| scratch.group(i)).collect())
    }

    /// Go's `FindStringSubmatch`: the text of the match and of each group
    /// ("" for a group that didn't participate), or `None`.
    pub fn find_submatch<'s>(&self, s: &'s str) -> Option<Vec<&'s str>> {
        Some(
            self.find_submatch_index(s)?
                .into_iter()
                .map(|g| g.map_or("", |(a, b)| &s[a..b]))
                .collect(),
        )
    }

    /// Go's `ReplaceAllString`: `src` with each match replaced by `repl`,
    /// in which `$1`, `${1}`, `$name` and `${name}` stand for the text of a
    /// group and `$$` for `$`.  As in Go, groups are extracted only if
    /// `repl` has a `$`.
    pub fn replace_all(&self, src: &str, repl: &str) -> String {
        let expand = repl.contains('$');
        let mut scratch = Scratch::default();
        let mut out = String::new();
        let mut last = 0;
        for m in self.re.find_iter(src) {
            out.push_str(&src[last..m.start()]);
            if expand {
                self.submatches(&mut scratch, src, m.start(), m.end());
                self.expand(&mut out, repl, src, &scratch);
            } else {
                out.push_str(repl);
            }
            last = m.end();
        }
        out.push_str(&src[last..]);
        out
    }

    /// Go's `Regexp.expand`.
    fn expand(&self, dst: &mut String, mut template: &str, src: &str, scratch: &Scratch) {
        let group = |i: usize| scratch.group(i).map(|(a, b)| &src[a..b]);
        while let Some(k) = template.find('$') {
            dst.push_str(&template[..k]);
            template = &template[k + 1..];
            if let Some(rest) = template.strip_prefix('$') {
                dst.push('$');
                template = rest;
                continue;
            }
            let Some((name, num, rest)) = extract(template) else {
                // Malformed; treat $ as raw text.
                dst.push('$');
                continue;
            };
            template = rest;
            match num {
                Some(num) => {
                    if num < self.names.len()
                        && let Some(s) = group(num)
                    {
                        dst.push_str(s);
                    }
                }
                None => {
                    for (i, n) in self.names.iter().enumerate() {
                        if n == name
                            && let Some(s) = group(i)
                        {
                            dst.push_str(s);
                            break;
                        }
                    }
                }
            }
        }
        dst.push_str(template);
    }
}

/// The capture slots of a match: the start and end of each group.
type Slots = Vec<Option<NonMaxUsize>>;

/// The engines that extract the groups of a match from its span, as the
/// meta engine does after finding it: a bounded backtracker when the span
/// fits its bit set of visited states and positions (256 KB), and
/// otherwise a Pike VM ([`Groups::pike`]).
#[derive(Debug)]
struct Groups {
    nfa: NFA,
    backtrack: BoundedBacktracker,
}

impl Groups {
    /// The slots of the match of `hay` at `start..end` (which the meta
    /// regex found, so it's the leftmost-first match anchored at `start`).
    /// Leaves them in `scratch.slots`.
    fn slots(&self, scratch: &mut Scratch, hay: &[u8], start: usize, end: usize) {
        let len = self.nfa.group_info().slot_len();
        let mut slots = std::mem::take(&mut scratch.slots);
        slots.clear();
        slots.resize(len, None);
        if end - start <= self.backtrack.max_haystack_len() {
            let input = Input::new(hay).range(start..end).anchored(Anchored::Yes);
            let cache = scratch
                .backtrack
                .get_or_insert_with(|| self.backtrack.create_cache());
            if let Ok(Some(_)) = self.backtrack.try_search_slots(cache, &input, &mut slots) {
                scratch.slots = slots;
                return;
            }
            slots.fill(None);
        }
        scratch.slots = self.pike(scratch, hay, start, end, slots);
    }

    /// A Pike VM for the leftmost-first match anchored at `start` and
    /// ending by `end` (look-arounds see all of `hay`).  Its cost is
    /// bounded as Go's NFA's is: time by the span's length times the NFA's
    /// states, and memory by the live threads times the slots, where the
    /// meta engine's Pike VM allocates a table of every state's slots.
    /// Threads share their slots until one sets a slot, and a thread whose
    /// slots aren't shared sets it in place, so a chain of a million
    /// groups (`()` repeated) costs no copies.
    fn pike(
        &self,
        scratch: &mut Scratch,
        hay: &[u8],
        start: usize,
        end: usize,
        init: Slots,
    ) -> Slots {
        let nfa = &self.nfa;
        let n = nfa.states().len();
        let (clist, nlist) = scratch
            .pike
            .get_or_insert_with(|| (Threads::new(n), Threads::new(n)));
        let (mut clist, mut nlist) = (clist, nlist);
        clist.clear();
        let mut stack = Vec::new();
        let init = Rc::new(init);
        clist.add(nfa, hay, &mut stack, nfa.start_anchored(), start, init);
        let mut best = None;
        let mut at = start;
        // The threads that step on the byte at `at`, in priority order.
        // They're found before any is added to nlist, so the threads that
        // don't step have dropped their slots by then, and a thread that
        // was the only one to share its slots with them sets them in place.
        let mut steps = Vec::new();
        while !clist.threads.is_empty() {
            nlist.clear();
            for (sid, slots) in clist.threads.drain(..) {
                let next = match nfa.state(sid) {
                    State::Match { .. } => {
                        // Lower-priority threads are cut.
                        best = Some(slots);
                        break;
                    }
                    _ if at >= end => None,
                    State::ByteRange { trans } => trans.matches_byte(hay[at]).then_some(trans.next),
                    State::Sparse(t) => t.matches_byte(hay[at]),
                    State::Dense(t) => t.matches_byte(hay[at]),
                    _ => None,
                };
                if let Some(next) = next {
                    steps.push((next, slots));
                }
            }
            for (next, slots) in steps.drain(..) {
                nlist.add(nfa, hay, &mut stack, next, at + 1, slots);
            }
            if at >= end {
                break;
            }
            std::mem::swap(&mut clist, &mut nlist);
            at += 1;
        }
        clist.clear();
        nlist.clear();
        best.map(Rc::unwrap_or_clone)
            .unwrap_or_else(|| vec![None; nfa.group_info().slot_len()])
    }
}

/// What a search for groups leaves and reuses: the match's span, the
/// slots, and the engines' caches.
#[derive(Default)]
struct Scratch {
    span: (usize, usize),
    slots: Slots,
    backtrack: Option<regex_automata::nfa::thompson::backtrack::Cache>,
    pike: Option<(Threads, Threads)>,
}

impl Scratch {
    /// The start and end of group `i` (0 for the whole match), or `None`
    /// if it didn't participate.
    fn group(&self, i: usize) -> Option<(usize, usize)> {
        if i == 0 {
            return Some(self.span);
        }
        match (self.slots.get(2 * i)?, self.slots.get(2 * i + 1)?) {
            (Some(a), Some(b)) => Some((a.get(), b.get())),
            _ => None,
        }
    }
}

/// A Pike VM's list of threads in priority order, each at a state with
/// a byte transition or a match, and the states its epsilon closures
/// visited.
struct Threads {
    threads: Vec<(StateID, Rc<Slots>)>,
    seen: Vec<bool>,
    touched: Vec<StateID>,
}

impl Threads {
    fn new(states: usize) -> Threads {
        Threads {
            threads: Vec::new(),
            seen: vec![false; states],
            touched: Vec::new(),
        }
    }

    fn clear(&mut self) {
        for sid in self.touched.drain(..) {
            self.seen[sid.as_usize()] = false;
        }
        self.threads.clear();
    }

    /// Adds the epsilon closure of `sid` at `at`, depth first in priority
    /// order (with an explicit stack: a chain of epsilon states can be
    /// millions long).
    fn add(
        &mut self,
        nfa: &NFA,
        hay: &[u8],
        stack: &mut Vec<(StateID, Rc<Slots>)>,
        sid: StateID,
        at: usize,
        slots: Rc<Slots>,
    ) {
        stack.push((sid, slots));
        while let Some((sid, mut slots)) = stack.pop() {
            if std::mem::replace(&mut self.seen[sid.as_usize()], true) {
                continue;
            }
            self.touched.push(sid);
            match nfa.state(sid) {
                State::ByteRange { .. }
                | State::Sparse(_)
                | State::Dense(_)
                | State::Match { .. } => self.threads.push((sid, slots)),
                State::Fail => {}
                State::Look { look, next } => {
                    if nfa.look_matcher().matches(*look, hay, at) {
                        stack.push((*next, slots));
                    }
                }
                State::Union { alternates } => {
                    for &alt in alternates.iter().rev() {
                        stack.push((alt, Rc::clone(&slots)));
                    }
                }
                State::BinaryUnion { alt1, alt2 } => {
                    stack.push((*alt2, Rc::clone(&slots)));
                    stack.push((*alt1, slots));
                }
                State::Capture { next, slot, .. } => {
                    if let Some(s) = Rc::make_mut(&mut slots).get_mut(slot.as_usize()) {
                        *s = NonMaxUsize::new(at);
                    }
                    stack.push((*next, slots));
                }
            }
        }
    }
}

/// Go's `extract`: the name and number (if it's a number) of the group
/// that a `$` reference at the start of `s` refers to, and the rest of `s`.
fn extract(s: &str) -> Option<(&str, Option<usize>, &str)> {
    let (brace, s) = match s.strip_prefix('{') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let i = s
        .find(|c: char| !unicode::is_letter(c) && !unicode::is_digit(c) && c != '_')
        .unwrap_or(s.len());
    if i == 0 {
        return None;
    }
    let name = &s[..i];
    let mut rest = &s[i..];
    if brace {
        rest = rest.strip_prefix('}')?;
    }
    let mut num: Option<usize> = Some(0);
    for c in name.bytes() {
        num = match num {
            Some(n) if c.is_ascii_digit() && n < 100_000_000 => {
                Some(n * 10 + usize::from(c - b'0'))
            }
            _ => None,
        };
        if num.is_none() {
            break;
        }
    }
    // Disallow leading zeros.
    if name.len() > 1 && name.starts_with('0') {
        num = None;
    }
    Some((name, num, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(expr: &str) -> String {
        match Regexp::compile(expr) {
            Ok(_) => "<nil>".to_string(),
            Err(err) => err.to_string(),
        }
    }

    /// Errors as Go 1.27's regexp.Compile reports them.
    #[test]
    fn errors() {
        for (expr, want) in [
            (
                "a**",
                "error parsing regexp: invalid nested repetition operator: `**`",
            ),
            (
                "a*?*",
                "error parsing regexp: invalid nested repetition operator: `*?*`",
            ),
            (
                "*",
                "error parsing regexp: missing argument to repetition operator: `*`",
            ),
            (
                "(*)",
                "error parsing regexp: missing argument to repetition operator: `*`",
            ),
            (
                "a|*",
                "error parsing regexp: missing argument to repetition operator: `*`",
            ),
            (
                "x{1001}",
                "error parsing regexp: invalid repeat count: `{1001}`",
            ),
            (
                "(x{500}){3}",
                "error parsing regexp: invalid repeat count: `{3}`",
            ),
            (
                "(?:a{1000}){1000}",
                "error parsing regexp: invalid repeat count: `{1000}`",
            ),
            (
                r"\xZZ",
                "error parsing regexp: invalid escape sequence: `\\xZZ`",
            ),
            (
                r"\x",
                "error parsing regexp: invalid escape sequence: `\\x`",
            ),
            (
                r"\xA",
                "error parsing regexp: invalid escape sequence: `\\xA`",
            ),
            (
                r"\x{}",
                "error parsing regexp: invalid escape sequence: `\\x{}`",
            ),
            (
                r"\x{110000}",
                "error parsing regexp: invalid escape sequence: `\\x{110000`",
            ),
            (
                "[z-a]",
                "error parsing regexp: invalid character class range: `z-a`",
            ),
            (
                "[a--b]",
                "error parsing regexp: invalid character class range: `a--`",
            ),
            ("[a", "error parsing regexp: missing closing ]: `[a`"),
            (
                "[[:foo:]]",
                "error parsing regexp: invalid character class range: `[:foo:]`",
            ),
            (
                r"\p{Foo}",
                "error parsing regexp: invalid character class range: `\\p{Foo}`",
            ),
            (r"\pZ", "<nil>"),
            (
                r"\p",
                "error parsing regexp: invalid character class range: `\\p`",
            ),
            ("(?P<1a>x)", "<nil>"),
            (
                "(?P<a",
                "error parsing regexp: invalid named capture: `(?P<a`",
            ),
            (
                "(?P<>a)",
                "error parsing regexp: invalid named capture: `(?P<>`",
            ),
            (
                "(?x)",
                "error parsing regexp: invalid or unsupported Perl syntax: `(?x`",
            ),
            (
                "(?i-)",
                "error parsing regexp: invalid or unsupported Perl syntax: `(?i-)`",
            ),
            (
                "(?P=a)",
                "error parsing regexp: invalid or unsupported Perl syntax: `(?P`",
            ),
            (
                r"\8",
                "error parsing regexp: invalid escape sequence: `\\8`",
            ),
            (
                r"\q",
                "error parsing regexp: invalid escape sequence: `\\q`",
            ),
            (
                "\\",
                "error parsing regexp: trailing backslash at end of expression: ``",
            ),
            ("a)", "error parsing regexp: unexpected ): `a)`"),
            ("(a", "error parsing regexp: missing closing ): `(a`"),
            (
                r"\C",
                "error parsing regexp: invalid escape sequence: `\\C`",
            ),
            (
                r"[\b]",
                "error parsing regexp: invalid escape sequence: `\\b`",
            ),
            (
                "x{2}{3}",
                "error parsing regexp: invalid nested repetition operator: `{2}{3}`",
            ),
            (
                "(?i)*",
                "error parsing regexp: missing argument to repetition operator: `*`",
            ),
            ("a(?i)*", "<nil>"),
            ("^*", "<nil>"),
            (r"\p{Old_Italic}", "<nil>"),
            ("[]", "error parsing regexp: missing closing ]: `[]`"),
            ("[^]", "error parsing regexp: missing closing ]: `[^]`"),
            (
                &"(".repeat(999).to_string(),
                "error parsing regexp: missing closing ): `",
            ),
        ] {
            let got = err(expr);
            assert!(got.starts_with(want), "{expr}: got {got}, want {want}");
        }
        let deep = format!("{}{}", "(".repeat(999), ")".repeat(999));
        assert_eq!(err(&deep), "<nil>");
        let deep = format!("{}a{}", "(".repeat(1001), ")".repeat(1001));
        assert!(err(&deep).starts_with("error parsing regexp: expression nests too deeply"));
        let deep = format!("{}a{}", "(?:".repeat(5000), ")".repeat(5000));
        assert_eq!(err(&deep), "<nil>");
        assert_eq!(err(&"a*".repeat(3000)), "<nil>");
        assert_eq!(err(r"\pL{1000}"), "<nil>");
    }

    /// Go's size limits, at the boundaries Go 1.27 has.
    #[test]
    fn large() {
        let large = |expr: &str| {
            let t = translate(expr);
            matches!(
                t,
                Err(SyntaxError {
                    code: ErrorCode::Large,
                    ..
                })
            )
        };
        // Runes: Go's limit over the size of the class (two per range).
        let max = |expr: &str| (128 << 20) / 4 / syntax::dump(expr).split(' ').count();
        let n = max(r"\pL");
        assert!(!large(&r"\pL".repeat(n)));
        assert!(large(&r"\pL".repeat(n + 1)));
        let folded = max(r"(?i)\pL");
        assert!(!large(&format!("(?i){}", r"\pL".repeat(folded))));
        assert!(large(&format!("(?i){}", r"\pL".repeat(folded + 1))));
        // Size.
        assert!(!large(&"a{1000}".repeat(3355)));
        assert!(large(&"a{1000}".repeat(3356)));
        assert!(large(&format!("{}a{{1000}})", "a{1000}".repeat(3355))));
        // Size, once the node count reaches Go's limit.
        assert!(!large(&"ab*".repeat(1118480)));
        assert!(large(&"ab*".repeat(1118481)));
        // The first error Go finds.
        assert!(large(&format!("{})", r"\pL".repeat(n + 1))));
    }

    /// Go's limits where Go's parser shapes the tree first: it factors
    /// alternations (`a{1000}b|a{1000}c` is `a{1000}[bc]`), merges
    /// literals (`ab` is one node) and alternatives of one character
    /// (`a|b` is `[ab]`), and collapses what's open before it sees a `(`
    /// is missing.  Go 1.27's results; the runtime's first port, which
    /// approximated Go's accounting, got each of these wrong.
    #[test]
    fn limits_after_shaping() {
        let nest = |open: &str, inner: &str, n: usize| {
            format!("{}{inner}{}", open.repeat(n), ")".repeat(n))
        };
        for (expr, want) in [
            ("(?:a{1000}b|a{1000}c)".repeat(2000), Ok(0)),
            ("(?:a{1000}b|a{1000}c)".repeat(4000), Err(ErrorCode::Large)),
            (
                format!("({}", "a{1000}".repeat(3356)),
                Err(ErrorCode::Large),
            ),
            (nest("(", "ab|ac", 998), Ok(998)),
            (nest("(", "ab|cd", 998), Ok(998)),
            (nest("(", "a|b", 999), Ok(999)),
            (nest("(", "a*", 999), Err(ErrorCode::NestingDepth)),
            (
                format!("{0}|{0}", "x{1000}".repeat(3355)),
                Err(ErrorCode::NestingDepth),
            ),
        ] {
            let got = Regexp::compile(&expr)
                .map(|re| re.num_subexp())
                .map_err(|err| err.code);
            assert_eq!(got, want, "{}...", &expr[..40]);
        }
    }

    /// A pattern that repeats a case-folded `\p` class folds it once, and
    /// a class's ranges are appended in place, not copied for each item
    /// (each took more than 10 s before).
    #[test]
    fn large_classes_parse_quickly() {
        let any = format!("(?i){}", r"\p{Any}".repeat(30_000));
        let class: String = (0..300_000)
            .map(|i| char::from_u32(0x20000 + 2 * i).unwrap())
            .collect();
        let class = format!("[{class}]");
        for expr in [any, class] {
            within(5, move || syntax::check(&expr).unwrap());
        }
    }

    fn submatch(expr: &str, s: &str) -> Option<Vec<String>> {
        let re = Regexp::compile(expr).unwrap_or_else(|err| panic!("{expr}: {err}"));
        let m = re.find_submatch(s);
        assert_eq!(re.is_match(s), m.is_some(), "is_match: {expr} on {s:?}");
        m.map(|m| m.into_iter().map(str::to_string).collect())
    }

    thread_local! {
        /// The number of times [`Regexp::is_match`] fell back on find.
        pub(super) static FALLBACKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// is_match falls back on find (which reads to the end of a match,
    /// all of `s` here) only when the meta engine says no.
    #[test]
    fn is_match_falls_back_only_on_no() {
        let s = "x".repeat(1 << 20);
        for (expr, want, fallbacks) in [
            ("(?s).*", true, 0),
            ("[a-z]*", true, 0),
            (r"\pL*", true, 0),
            ("(?:ab)*", true, 0),
            ("x", true, 0),
            // Can't match empty: no fallback.
            ("y", false, 0),
            // Can match empty, but no: the fallback confirms it.
            ("^z*$", false, 1),
        ] {
            let re = Regexp::compile(expr).unwrap();
            FALLBACKS.with(|n| n.set(0));
            let got = re.is_match(&s);
            assert_eq!(got, want, "{expr}");
            assert_eq!(FALLBACKS.with(|n| n.get()), fallbacks, "{expr}");
        }
    }

    /// Matches as Go's FindStringSubmatch finds them.
    #[test]
    fn matches() {
        for (expr, s, want) in [
            ("(a)|(b)", "b", Some(vec!["b", "", "b"])),
            (r"\d+", "x١23", Some(vec!["23"])),
            (r"\w+", "héllo", Some(vec!["h"])),
            (r"\s", "\u{b}", None),
            (r"[[:alpha:]]+", "abc1", Some(vec!["abc"])),
            (r"\pL+", "héllo1", Some(vec!["héllo"])),
            (r"\p{Greek}+", "αβγ", Some(vec!["αβγ"])),
            (r"\p{^Greek}+", "aαβγ", Some(vec!["a"])),
            (r"\Q.*\E", "a.*b", Some(vec![".*"])),
            (r"\Q.*", "a.*b", Some(vec![".*"])),
            ("a{,2}", "a{,2}", Some(vec!["a{,2}"])),
            (r"\<", "<", Some(vec!["<"])),
            ("[[]", "[", Some(vec!["["])),
            ("[]a]+", "]a", Some(vec!["]a"])),
            ("[a&&b]", "&", Some(vec!["&"])),
            ("[+--]+", "+,-", Some(vec!["+,-"])),
            ("[a~~b]", "~", Some(vec!["~"])),
            (r"\101", "A", Some(vec!["A"])),
            (r"\0", "\0", Some(vec!["\0"])),
            (r"\x41\x{42}", "AB", Some(vec!["AB"])),
            ("a(?i)*", "aaa", Some(vec!["aaa"])),
            ("^*x", "x", Some(vec!["x"])),
            ("(?U)a+", "aaa", Some(vec!["a"])),
            ("(?U)a+?", "aaa", Some(vec!["aaa"])),
            ("(?U:a+)a", "aaa", Some(vec!["aa"])),
            ("(?P<1a>x)", "x", Some(vec!["x", "x"])),
            (r"\bfoo\b", "éfooé", Some(vec!["foo"])),
            ("(?m)^b$", "a\nb\nc", Some(vec!["b"])),
            ("(?s).+", "a\nb", Some(vec!["a\nb"])),
            (".+", "a\nb", Some(vec!["a"])),
            ("[^a]", "\n", Some(vec!["\n"])),
            (r"\x{D800}|b", "b", Some(vec!["b"])),
            (r"[\x{D800}-\x{E000}]", "\u{E000}", Some(vec!["\u{E000}"])),
            (r"[^\x{D800}]", "a", Some(vec!["a"])),
            ("(?i)k", "\u{212A}", Some(vec!["\u{212A}"])),
            ("(?i:a)b", "Ab", Some(vec!["Ab"])),
            ("(?i:a)b", "AB", None),
            ("x*", "", Some(vec![""])),
            ("", "abc", Some(vec![""])),
            (r"\p{Any}", "\u{10FFFF}", Some(vec!["\u{10FFFF}"])),
            (r"\P{Any}", "a", None),
            (r"\p{Cs}", "a", None),
            (r"\p{Lc}", "a", Some(vec!["a"])),
            (r"\p{letter}", "a", Some(vec!["a"])),
            (r"\p{ascii}+", "aé", Some(vec!["a"])),
            (r"[\d\s]+", "1 2x", Some(vec!["1 2"])),
            (r"[^\D]+", "a12", Some(vec!["12"])),
            // ICU4X's tables (Unicode 18 or later), not the regex crate's.
            (r"\p{Lu}", "\u{A7CE}", Some(vec!["\u{A7CE}"])),
            (r"\p{Latin}", "\u{A7CE}", Some(vec!["\u{A7CE}"])),
            (r"\pL", "\u{A7DD}", Some(vec!["\u{A7DD}"])),
            (r"\p{Cn}", "\u{A7DD}", None),
            (r"\p{Assigned}", "\u{A7DD}", Some(vec!["\u{A7DD}"])),
            (r"\p{Sidetic}", "\u{10940}", Some(vec!["\u{10940}"])),
            (r"\p{Han}", "\u{31350}", Some(vec!["\u{31350}"])),
            // Go's case folding.
            ("(?i)ɤ", "\u{A7CB}", Some(vec!["\u{A7CB}"])),
            ("(?i)[ɤ]", "\u{A7CB}", Some(vec!["\u{A7CB}"])),
            ("(?i)[^ɤ]", "\u{A7CB}", None),
            (r"(?i)\w", "\u{212A}", Some(vec!["\u{212A}"])),
            (r"(?i)\W", "\u{212A}", None),
            (r"(?i)[^\W]", "\u{17F}", Some(vec!["\u{17F}"])),
            ("(?i)[[:upper:]]", "\u{17F}", Some(vec!["\u{17F}"])),
            (r"(?i)\p{Lu}", "\u{A7CF}", Some(vec!["\u{A7CF}"])),
            (r"(?i)\P{Lu}", "\u{A7CF}", None),
            (r"(?i)\p{ascii}", "\u{212A}", Some(vec!["\u{212A}"])),
            ("(?i)k(?-i)k", "\u{212A}K", None),
            // The meta engine's is_match says no (see Regexp::is_match).
            (r"ſ|\B", "sſS", Some(vec!["ſ"])),
            (r"\B|ſ", "sſS", Some(vec!["ſ"])),
            (r"(?i)\Qss\E", "\u{17F}S", Some(vec!["\u{17F}S"])),
        ] {
            let want = want.map(|v| v.into_iter().map(str::to_string).collect::<Vec<_>>());
            assert_eq!(submatch(expr, s), want, "{expr} on {s:?}");
        }
    }

    /// Replacements as Go's ReplaceAllString makes them.
    #[test]
    fn replace() {
        for (expr, s, repl, want) in [
            (
                "(?P<x>b)",
                "abc",
                "[$x][${x}][$1][$1x][$$][$][${1]",
                "a[b][b][b][][$][$][${1]c",
            ),
            ("a*", "baaac", "X", "XbXcX"),
            ("", "abc", "-", "-a-b-c-"),
            ("(?P<n>a)|(?P<n>b)", "aXbX", "<$n>", "<a>X<b>X"),
            (r"\b", "héllo", "|", "|h|é|llo|"),
            ("x*", "aé", "-", "-a-é-"),
            ("a(x*)b", "-ab-axxb-", "$1", "--xx-"),
            ("(a)", "a", "${01}$01", ""),
        ] {
            let re = Regexp::compile(expr).expect("valid");
            assert_eq!(re.replace_all(s, repl), want, "{expr}");
        }
    }

    #[test]
    fn unicode_names() {
        for name in [
            "Any",
            "Ascii",
            "Assigned",
            "L",
            "Lc",
            "Cn",
            "Cs",
            "Punct",
            "Decimal_Number",
            "Greek",
            "Han",
            "Sidetic",
        ] {
            for expr in [format!(r"\p{{{name}}}"), format!(r"(?i)[^\P{{{name}}}]")] {
                let re = Regexp::compile(&expr);
                assert!(re.is_ok(), "{expr}");
            }
        }
    }

    /// Runs `f` on its own thread and fails if it takes longer than
    /// `secs`, so that a regression fails instead of hanging.
    fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(secs))
            .expect("timed out")
    }

    /// Groups are extracted at a cost bounded by the span's length times
    /// the NFA's states, and memory by the live threads times the slots,
    /// where the meta engine allocated every state's slots for any search
    /// once the backtracker didn't fit: `(.)` repeated 3000 times on 100 KB
    /// took 22 s and 1.2 GB, 8000 times took 20 GB, and 20000 times, or
    /// `()` a million times, about 95 GB.
    #[test]
    fn many_groups() {
        within(60, || {
            let re = Regexp::compile(&"(.)".repeat(8000)).unwrap();
            // The meta engine's slots are for the whole match only.
            let pid = regex_automata::PatternID::ZERO;
            assert_eq!(re.re.group_info().group_len(pid), 1);
            let s = "x".repeat(8000);
            assert!(re.is_match(&s));
            assert_eq!(re.find_all(&s), [(0, 8000)]);
            let m = re.find_submatch_index(&s).unwrap();
            assert_eq!(m[8000], Some((7999, 8000)));
        });
        within(60, || {
            let re = Regexp::compile(&"(.)".repeat(3000)).unwrap();
            let s = "x".repeat(100_000);
            let m = re.find_submatch_index(&s).unwrap();
            assert_eq!(m.len(), 3001);
            assert_eq!(m[0], Some((0, 3000)));
            assert_eq!(m[3000], Some((2999, 3000)));
            let s = "xy".repeat(3001);
            let out = re.replace_all(&s, "${3000}$1");
            assert_eq!(out, "yxyxxy");
        });
        within(60, || {
            let re = Regexp::compile(&"()".repeat(100_000)).unwrap();
            let m = re.find_submatch_index("abc").unwrap();
            assert_eq!(m.len(), 100_001);
            assert!(m.iter().all(|g| *g == Some((0, 0))));
            assert_eq!(re.replace_all("abc", "<$100000>"), "<>a<>b<>c<>");
            assert_eq!(re.replace_all("abc", "-"), "-a-b-c-");
            assert!(re.is_match("abc"));
        });
    }

    /// The submatches of the first match as the meta engine's own capture
    /// search finds them.
    fn meta_submatches(expr: &str, s: &str) -> Option<Submatches> {
        let t = translate(expr).unwrap();
        let re = meta::Builder::new()
            .configure(
                meta::Config::new()
                    .match_kind(regex_automata::MatchKind::LeftmostFirst)
                    .utf8_empty(true),
            )
            .build_from_hir(&t.hir)
            .unwrap();
        let mut caps = re.create_captures();
        re.captures(s, &mut caps);
        caps.is_match().then(|| {
            (0..t.names.len())
                .map(|i| caps.get_group(i).map(|m| (m.start, m.end)))
                .collect()
        })
    }

    /// The groups this module finds, by the backtracker and by the Pike VM,
    /// agree with the meta engine's on random patterns and inputs.
    #[test]
    fn groups_agree() {
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut rand = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        fn pattern(rand: &mut impl FnMut(usize) -> usize, depth: usize) -> String {
            const ATOMS: &[&str] = &[
                "a", "b", "é", ".", "[ab]", r"\b", r"\B", "^", "$", "(?m:^)", "(?m:$)", "", r"\w",
                "(?i:A)",
            ];
            if depth == 0 || rand(3) == 0 {
                return ATOMS[rand(ATOMS.len())].to_string();
            }
            let x = pattern(rand, depth - 1);
            match rand(10) {
                0 => format!("({x})"),
                1 => format!("(?P<n>{x})"),
                2 => format!("(?:{x})*"),
                3 => format!("({x})+?"),
                4 => format!("({x})?"),
                5 => format!("(?:{x}){{1,3}}"),
                6 => format!("{x}|{}", pattern(rand, depth - 1)),
                7 => format!("({x}|{})", pattern(rand, depth - 1)),
                _ => format!("{x}{}", pattern(rand, depth - 1)),
            }
        }
        const CHARS: &[&str] = &["a", "b", "é", "\n", " "];
        let mut groups = 0;
        for _ in 0..3000 {
            let expr = pattern(&mut rand, 4);
            let s: String = (0..rand(12)).map(|_| CHARS[rand(CHARS.len())]).collect();
            let re = Regexp::compile(&expr).unwrap();
            let want = meta_submatches(&expr, &s);
            assert_eq!(re.find_submatch_index(&s), want, "{expr:?} on {s:?}");
            let (Some(g), Some(m)) = (&re.groups, re.re.find(&s)) else {
                continue;
            };
            groups += 1;
            let mut scratch = Scratch::default();
            let init = vec![None; g.nfa.group_info().slot_len()];
            scratch.slots = g.pike(&mut scratch, s.as_bytes(), m.start(), m.end(), init);
            scratch.span = (m.start(), m.end());
            let pike: Submatches = (0..re.names.len()).map(|i| scratch.group(i)).collect();
            assert_eq!(Some(pike), want, "pike: {expr:?} on {s:?}");
            assert_eq!(
                scratch.slots[..2],
                [NonMaxUsize::new(m.start()), NonMaxUsize::new(m.end())],
                "pike span: {expr:?} on {s:?}"
            );
        }
        assert!(groups > 1000, "{groups}");
    }
}
