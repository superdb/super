//! Go's regular expressions (the `regexp` and `regexp/syntax` packages,
//! RE2 syntax) on the `regex-automata` crate.
//!
//! Go's syntax and the `regex` crate's differ in places, so a pattern is
//! parsed here as Go's `regexp/syntax` parser parses it, reporting the
//! errors Go reports (code and offending text), and translated directly
//! into the `regex-syntax` crate's high-level IR ([`Hir`]), which
//! `regex-automata`'s meta regex engine (the engine behind the `regex`
//! crate) compiles:
//!
//! - `\d`, `\s`, `\w` and `\b` are ASCII in Go (and `\s` excludes `\v`),
//!   so they become ASCII classes and ASCII word boundaries.
//! - Every class (`[...]`, `\pN`, `\p{Name}`, `\d`, `[:alpha:]`) is
//!   computed here as Go computes it, from Go's Unicode tables
//!   ([`gounicode`](super::gounicode), Unicode 17.0 for Go 1.27), so it
//!   doesn't depend on the `regex` crate's Unicode version (or its
//!   `\p{Greek}`, which is the script extension, not the script).  Each
//!   `\p` class is computed once per pattern.
//! - Case folding (`(?i)`) is done here too, with Go's `unicode.SimpleFold`
//!   orbits: a literal becomes the class of its orbit, and classes are
//!   folded as Go folds them (e.g., `(?i)\w` matches U+212A, the Kelvin
//!   sign, and `(?i)\p{Lo}` isn't folded at all).
//! - `(?m)`, `(?s)` and `(?U)` are applied here as Go's parser applies
//!   them, to each `^`, `$`, `.` and repetition.
//! - Capture groups are unnamed in the IR: Go allows names the `regex`
//!   crate doesn't (e.g., a leading digit) and duplicates, so names are
//!   kept here for [`Regexp::replace_all`]'s `$name`.
//!
//! Matching semantics (leftmost-first, submatches, empty matches in
//! `ReplaceAll`) are the same.  Groups are extracted from a match's span
//! only when they're needed, by engines whose memory is bounded as Go's
//! is (see [`Regexp`]).  Go's limits on nesting (`expression nests
//! too deeply`) and size (`expression too large`: the runes in its parse
//! tree, and the estimated program size once its node count times its
//! repeat counts gets big) are checked here as Go's parser checks them,
//! following the nodes Go allocates, merges and reuses (but not Go's
//! factoring of common prefixes out of alternations).  The meta engine's
//! NFA is over bytes, so a Unicode class costs it hundreds of states and
//! a `.` about ten where each costs Go one instruction; patterns that Go
//! accepts can exceed [`NFA_SIZE_LIMIT`] (see port/DIVERGENCES.md).

use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;

use std::sync::Arc;

use regex_automata::nfa::thompson::WhichCaptures;
use regex_automata::nfa::thompson::backtrack::BoundedBacktracker;
use regex_automata::nfa::thompson::{self, NFA, State};
use regex_automata::util::primitives::{NonMaxUsize, StateID};
use regex_automata::{Anchored, Input, meta};
use regex_syntax::hir::{self, Hir, Look};

use super::gounicode::{self, MAX_RUNE};

/// Go's `syntax.ErrorCode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum ErrorCode {
    InternalError,
    InvalidCharClass,
    InvalidCharRange,
    InvalidEscape,
    InvalidNamedCapture,
    InvalidPerlOp,
    InvalidRepeatOp,
    InvalidRepeatSize,
    InvalidUtf8,
    MissingBracket,
    MissingParen,
    MissingRepeatArgument,
    TrailingBackslash,
    UnexpectedParen,
    NestingDepth,
    Large,
}

impl ErrorCode {
    /// Go's `ErrorCode.String`.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::InternalError => "regexp/syntax: internal error",
            ErrorCode::InvalidCharClass => "invalid character class",
            ErrorCode::InvalidCharRange => "invalid character class range",
            ErrorCode::InvalidEscape => "invalid escape sequence",
            ErrorCode::InvalidNamedCapture => "invalid named capture",
            ErrorCode::InvalidPerlOp => "invalid or unsupported Perl syntax",
            ErrorCode::InvalidRepeatOp => "invalid nested repetition operator",
            ErrorCode::InvalidRepeatSize => "invalid repeat count",
            ErrorCode::InvalidUtf8 => "invalid UTF-8",
            ErrorCode::MissingBracket => "missing closing ]",
            ErrorCode::MissingParen => "missing closing )",
            ErrorCode::MissingRepeatArgument => "missing argument to repetition operator",
            ErrorCode::TrailingBackslash => "trailing backslash at end of expression",
            ErrorCode::UnexpectedParen => "unexpected )",
            ErrorCode::NestingDepth => "expression nests too deeply",
            ErrorCode::Large => "expression too large",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Go's `syntax.Error`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxError {
    /// The kind of error.
    pub code: ErrorCode,
    /// The offending part of the expression.
    pub expr: String,
}

impl SyntaxError {
    fn new(code: ErrorCode, expr: &str) -> SyntaxError {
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

/// The limit on the size of the meta engine's NFA, in bytes of heap (the
/// `regex` crate's `size_limit`).  Peak memory while compiling is a few
/// times this.  Go's own limits (see [`MAX_SIZE`] and [`MAX_RUNES`]) are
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
        self.re.is_match(s)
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
        .find(|c: char| !gounicode::is_letter(c) && !gounicode::is_digit(c) && c != '_')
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

/// Go's `maxHeight`, the limit on the height of a parse tree.
const MAX_HEIGHT: u32 = 1000;

/// Go's limit on repeat counts.
const MAX_REPEAT: u32 = 1000;

/// Go's `maxSize`, the limit on the estimated size of the compiled
/// program in instructions (Go's `calcSize`).
const MAX_SIZE: i64 = (128 << 20) / 40;

/// Go's `maxRunes`, the limit on the number of runes in the parse tree:
/// two for each range of a class and one for each literal character.
const MAX_RUNES: usize = (128 << 20) / 4;

/// A Go pattern translated for the `regex-automata` crate.
pub(crate) struct Translated {
    /// The expression.
    pub hir: Hir,
    /// The group names (see [`Regexp`]).
    pub names: Vec<String>,
}

/// Parses `expr` as Go's `syntax.Parse` does with Go's `regexp.Compile`
/// flags (`Perl`), translating it for the `regex-automata` crate.
pub(crate) fn translate(expr: &str) -> Result<Translated, SyntaxError> {
    Parser {
        whole: expr,
        stack: Vec::new(),
        flags: Flags::default(),
        names: vec![String::new()],
        runes: 0,
        nodes: 0,
        repeats: 1,
        tracking: false,
        unicode_classes: HashMap::new(),
        bars: vec![false],
    }
    .parse()
}

/// The flags Go's parser changes as it goes.  OneLine is `!multiline`.
#[derive(Clone, Copy, Default, PartialEq)]
struct Flags {
    fold: bool,
    multiline: bool,
    dotnl: bool,
    nongreedy: bool,
}

/// An element of the parse stack (Go's stack of `Regexp`s, with Go's
/// pseudo-ops `opLeftParen` and `opVerticalBar`).
enum Item {
    Atom {
        hir: Hir,
        height: u32,
        /// The largest product of repeat counts on a path through the
        /// atom (see Go's `repeatIsValid`).
        prod: u32,
        /// Go's `calcSize`.
        size: i64,
        kind: Kind,
        /// The runes of Go's node (a literal or class), which Go counts
        /// again each time it pushes the node.
        runes: usize,
    },
    Paren {
        /// The index of a capture group.
        cap: Option<u32>,
        saved: Flags,
    },
    Bar,
}

/// What Go's node for an atom is, for Go's merging of nodes.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A literal character, which Go merges with a preceding one.
    Literal,
    /// A class (or `.`), which Go merges with an alternative that's a
    /// literal character or a class.
    Class,
    Other,
}

impl Kind {
    /// Go's `isCharClass`.
    fn is_char_class(self) -> bool {
        self != Kind::Other
    }
}

/// The key of a computed `\p` class: its canonical name, whether it's
/// folded and whether it's negated.
type UnicodeClassKey = (String, bool, bool);

struct Parser<'a> {
    whole: &'a str,
    stack: Vec<Item>,
    flags: Flags,
    names: Vec<String>,
    /// Go's `numRunes`.
    runes: usize,
    /// About Go's `numRegexp`, the number of nodes allocated (Go reuses
    /// nodes, e.g., merging literals).
    nodes: i64,
    /// Go's `repeats`, the product of the repeat counts seen before
    /// size tracking started.
    repeats: i64,
    /// Whether Go would be tracking sizes (Go's `size` map is non-nil).
    tracking: bool,
    /// For each open group (and the whole expression), whether it has a
    /// `|`, for which Go makes one node.
    bars: Vec<bool>,
    /// The `\p` classes computed so far, with their IR, since folding
    /// one is expensive and a pattern may repeat it many times.
    unicode_classes: HashMap<UnicodeClassKey, Rc<(Class, Hir)>>,
}

/// Go's `nextRune` (strings here are valid UTF-8): the first character of
/// `s` and its length, or U+FFFD and 0 if `s` is empty, as Go's
/// `utf8.DecodeRuneInString`.
fn next_rune(s: &str) -> (u32, usize) {
    match s.chars().next() {
        Some(c) => (c as u32, c.len_utf8()),
        None => (0xFFFD, 0),
    }
}

fn unhex(c: u32) -> Option<u32> {
    char::from_u32(c)?.to_digit(16)
}

fn is_alnum(c: u32) -> bool {
    char::from_u32(c).is_some_and(|c| c.is_ascii_alphanumeric())
}

/// A set of code points as Go's parser keeps one: a list of ranges.
type Class = Vec<(u32, u32)>;

/// Go's `cleanClass`: sorts the ranges and merges overlapping and
/// abutting ones.
fn clean_class(mut c: Class) -> Class {
    c.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut out: Class = Vec::with_capacity(c.len());
    for (lo, hi) in c {
        match out.last_mut() {
            Some(last) if lo <= last.1 + 1 => last.1 = last.1.max(hi),
            _ => out.push((lo, hi)),
        }
    }
    out
}

/// Go's `negateClass` (of a clean class).
fn negate_class(c: &[(u32, u32)]) -> Class {
    let mut out = Vec::with_capacity(c.len() + 1);
    let mut next = 0;
    for &(lo, hi) in c {
        if next < lo {
            out.push((next, lo - 1));
        }
        next = hi + 1;
    }
    if next <= MAX_RUNE {
        out.push((next, MAX_RUNE));
    }
    out
}

/// Go's `appendFoldedRange`: appends `lo`-`hi` and the case-fold orbits of
/// its code points to `c`.
fn append_folded_range(c: &mut Class, lo: u32, hi: u32) {
    c.push((lo, hi));
    gounicode::for_each_folding(lo, hi, |r| {
        let mut f = gounicode::simple_fold(r);
        while f != r {
            if !(lo..=hi).contains(&f) {
                c.push((f, f));
            }
            f = gounicode::simple_fold(f);
        }
    });
}

/// Go's `appendFoldedClass` (into a new class).
fn fold_class(c: &[(u32, u32)]) -> Class {
    let mut out = Vec::with_capacity(c.len());
    for &(lo, hi) in c {
        append_folded_range(&mut out, lo, hi);
    }
    clean_class(out)
}

/// The IR of a clean class.  Surrogates, which Go's parser accepts but
/// which can't occur in valid UTF-8, are dropped.
fn class_hir(c: &[(u32, u32)]) -> Hir {
    let ranges = c
        .iter()
        .flat_map(|&(lo, hi)| [(lo, hi.min(0xD7FF)), (lo.max(0xE000), hi)])
        .filter(|(lo, hi)| lo <= hi)
        .map(|(lo, hi)| {
            let c = |r| char::from_u32(r).expect("not a surrogate");
            hir::ClassUnicodeRange::new(c(lo), c(hi))
        });
    Hir::class(hir::Class::Unicode(hir::ClassUnicode::new(ranges)))
}

/// The IR of a literal character.
fn lit_hir(c: u32) -> Hir {
    match char::from_u32(c) {
        Some(ch) => Hir::literal(ch.to_string().into_bytes()),
        // A surrogate, which Go's parser accepts but which matches nothing
        // in valid UTF-8.
        None => Hir::fail(),
    }
}

/// Go's `calcSize` of a repetition of an expression of size `sub` (`max`
/// is -1 for no maximum).
fn repeat_size(min: i64, max: i64, sub: i64) -> i64 {
    let size = if max == -1 {
        if min == 0 { 2 + sub } else { 1 + min * sub }
    } else {
        max * sub + (max - min)
    };
    size.max(1)
}

impl Parser<'_> {
    fn err(&self, code: ErrorCode, expr: &str) -> SyntaxError {
        SyntaxError::new(code, expr)
    }

    /// Go's `literal`: `c`, or its case-fold orbit under `(?i)`.
    fn literal(&mut self, c: u32) -> Result<(), SyntaxError> {
        let hir = if self.flags.fold && gounicode::simple_fold(c) != c {
            class_hir(&fold_class(&[(c, c)]))
        } else {
            lit_hir(c)
        };
        self.push_node(hir, 1, Kind::Literal)
    }

    /// Go's `appendGroup`: the code points of a Perl or POSIX class,
    /// folded under `(?i)`.
    fn group(&self, (negate, class): Group) -> Class {
        let class = if self.flags.fold {
            fold_class(class)
        } else {
            class.to_vec()
        };
        if negate { negate_class(&class) } else { class }
    }

    /// Go's `push` of a node with `runes` runes and size 1.
    fn push_atom(&mut self, hir: Hir, runes: usize) -> Result<(), SyntaxError> {
        self.push_node(hir, runes, Kind::Other)
    }

    fn push_node(&mut self, hir: Hir, runes: usize, kind: Kind) -> Result<(), SyntaxError> {
        self.add_runes(runes)?;
        self.nodes += 1;
        self.maybe_concat();
        self.stack.push(Item::Atom {
            hir,
            height: 1,
            prod: 0,
            size: 1,
            kind,
            runes,
        });
        self.check_size(1, None)
    }

    /// Go's `maybeConcat`, which merges the top two items if they're
    /// literals, freeing a node for reuse.  The items are kept apart here
    /// (each in Go's place), but a run of literals is a single node in
    /// [`collapse`].
    fn maybe_concat(&mut self) {
        if two_literals(&self.stack) {
            self.nodes -= 1;
        }
    }

    /// Counts `runes` more runes, checking Go's `maxRunes`.
    fn add_runes(&mut self, runes: usize) -> Result<(), SyntaxError> {
        self.runes += runes;
        if self.runes > MAX_RUNES {
            return Err(self.err(ErrorCode::Large, self.whole));
        }
        Ok(())
    }

    /// Collapses `items` (Go's `concat` and `alternate`), counting the
    /// nodes and runes Go would and checking its limits.
    fn collapse(&mut self, items: Vec<Item>) -> Result<Collapsed, SyntaxError> {
        // Go's maybeConcat before collapsing.
        if two_literals(&items) {
            self.nodes -= 1;
        }
        let c = collapse(items);
        self.nodes += c.nodes;
        self.add_runes(c.repushed)?;
        self.check_size(c.size, None)?;
        Ok(c)
    }

    /// Go's `push` of a pseudo-node, `(` or `|` (one for all the `|`s
    /// of a group).
    fn push_pseudo(&mut self, item: Item) -> Result<(), SyntaxError> {
        let bars = self.bars.last_mut().expect("bars");
        match item {
            Item::Bar if *bars => {}
            Item::Bar => {
                *bars = true;
                self.nodes += 1;
            }
            _ => {
                self.bars.push(false);
                self.nodes += 1;
            }
        }
        self.maybe_concat();
        self.stack.push(item);
        self.check_size(1, None)
    }

    /// Pushes a clean class.
    fn push_class(&mut self, class: &[(u32, u32)]) -> Result<(), SyntaxError> {
        self.push_node(class_hir(class), 2 * class.len(), Kind::Class)
    }

    /// Go's `checkSize` of a node of size `size` just created (a `{...}`
    /// repetition with count `repeat`).  Like Go, sizes aren't checked
    /// until the number of nodes times the product of the repeat counts
    /// reaches [`MAX_SIZE`], so a long literal string is limited only by
    /// [`MAX_RUNES`].
    fn check_size(&mut self, size: i64, repeat: Option<i64>) -> Result<(), SyntaxError> {
        if !self.tracking {
            if let Some(n) = repeat {
                let n = n.max(1);
                self.repeats = if n > MAX_SIZE / self.repeats {
                    MAX_SIZE
                } else {
                    self.repeats * n
                };
            }
            if self.nodes < MAX_SIZE / self.repeats {
                return Ok(());
            }
            self.tracking = true;
            let large = |item: &Item| matches!(item, Item::Atom { size, .. } if *size > MAX_SIZE);
            if self.stack.iter().any(large) {
                return Err(self.err(ErrorCode::Large, self.whole));
            }
        }
        if size > MAX_SIZE {
            return Err(self.err(ErrorCode::Large, self.whole));
        }
        Ok(())
    }

    fn parse(mut self) -> Result<Translated, SyntaxError> {
        let whole = self.whole;
        let mut pos = 0;
        // The text from the start of the last repetition operator (Go's
        // lastRepeat), as a position in whole.
        let mut last_repeat: Option<usize> = None;
        while pos < whole.len() {
            let t = &whole[pos..];
            let mut repeat = None;
            match t.as_bytes()[0] {
                b'(' => {
                    if t.len() >= 2 && t.as_bytes()[1] == b'?' {
                        pos += self.parse_perl_flags(t)?;
                    } else {
                        self.names.push(String::new());
                        self.push_pseudo(Item::Paren {
                            cap: Some(self.names.len() as u32 - 1),
                            saved: self.flags,
                        })?;
                        pos += 1;
                    }
                }
                b'|' => {
                    self.push_pseudo(Item::Bar)?;
                    pos += 1;
                }
                b')' => {
                    self.parse_right_paren()?;
                    pos += 1;
                }
                b'^' => {
                    let look = if self.flags.multiline {
                        Look::StartLF
                    } else {
                        Look::Start
                    };
                    self.push_atom(Hir::look(look), 0)?;
                    pos += 1;
                }
                b'$' => {
                    let look = if self.flags.multiline {
                        Look::EndLF
                    } else {
                        Look::End
                    };
                    self.push_atom(Hir::look(look), 0)?;
                    pos += 1;
                }
                b'.' => {
                    let dot = if self.flags.dotnl {
                        hir::Dot::AnyChar
                    } else {
                        hir::Dot::AnyCharExceptLF
                    };
                    self.push_node(Hir::dot(dot), 0, Kind::Class)?;
                    pos += 1;
                }
                b'[' => pos += self.parse_class(t)?,
                b'*' | b'+' | b'?' => {
                    let counts = match t.as_bytes()[0] {
                        b'*' => (0, -1),
                        b'+' => (1, -1),
                        _ => (0, 1),
                    };
                    let after = self.repeat(counts, false, pos, pos + 1, last_repeat)?;
                    repeat = Some(pos);
                    pos = after;
                }
                b'{' => match parse_repeat(t) {
                    None => {
                        // If the repeat cannot be parsed, { is a literal.
                        self.literal('{' as u32)?;
                        pos += 1;
                    }
                    Some((min, max, n)) => {
                        let after = pos + n;
                        if min < 0
                            || min > MAX_REPEAT as i64
                            || max > MAX_REPEAT as i64
                            || (max >= 0 && min > max)
                        {
                            return Err(self.err(ErrorCode::InvalidRepeatSize, &whole[pos..after]));
                        }
                        let after = self.repeat((min, max), true, pos, after, last_repeat)?;
                        repeat = Some(pos);
                        pos = after;
                    }
                },
                b'\\' => pos += self.parse_backslash(t)?,
                _ => {
                    let (c, n) = next_rune(t);
                    self.literal(c)?;
                    pos += n;
                }
            }
            last_repeat = repeat;
        }
        if self
            .stack
            .iter()
            .any(|item| matches!(item, Item::Paren { .. }))
        {
            return Err(self.err(ErrorCode::MissingParen, whole));
        }
        let items = std::mem::take(&mut self.stack);
        let Collapsed { hir, height, .. } = self.collapse(items)?;
        if height > MAX_HEIGHT {
            return Err(self.err(ErrorCode::NestingDepth, whole));
        }
        Ok(Translated {
            hir,
            names: self.names,
        })
    }

    /// Go's `parsePerlFlags`: returns the length of `t` consumed.
    fn parse_perl_flags(&mut self, t: &str) -> Result<usize, SyntaxError> {
        let b = t.as_bytes();
        let starts_with_p = t.len() > 4 && b[2] == b'P' && b[3] == b'<';
        let starts_with_name = t.len() > 3 && b[2] == b'<';
        if starts_with_p || starts_with_name {
            let start = if starts_with_name { 3 } else { 4 };
            let Some(end) = t.find('>') else {
                return Err(self.err(ErrorCode::InvalidNamedCapture, t));
            };
            let capture = &t[..end + 1];
            let name = &t[start..end];
            if name.is_empty() || !name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric()) {
                return Err(self.err(ErrorCode::InvalidNamedCapture, capture));
            }
            self.names.push(name.to_string());
            self.push_pseudo(Item::Paren {
                cap: Some(self.names.len() as u32 - 1),
                saved: self.flags,
            })?;
            return Ok(end + 1);
        }
        // Non-capturing group.  Might also twiddle Perl flags.
        let mut pos = 2;
        let mut flags = self.flags;
        let mut negate = false;
        let mut saw_flag = false;
        while pos < t.len() {
            let (c, n) = next_rune(&t[pos..]);
            pos += n;
            let on = !negate;
            match char::from_u32(c).unwrap_or('\u{FFFD}') {
                'i' => {
                    flags.fold = on;
                    saw_flag = true;
                }
                'm' => {
                    flags.multiline = on;
                    saw_flag = true;
                }
                's' => {
                    flags.dotnl = on;
                    saw_flag = true;
                }
                'U' => {
                    flags.nongreedy = on;
                    saw_flag = true;
                }
                '-' => {
                    if negate {
                        break;
                    }
                    negate = true;
                    saw_flag = false;
                }
                c @ (':' | ')') => {
                    if negate && !saw_flag {
                        break;
                    }
                    if c == ':' {
                        // Open a new group.
                        self.push_pseudo(Item::Paren {
                            cap: None,
                            saved: self.flags,
                        })?;
                    }
                    self.flags = flags;
                    return Ok(pos);
                }
                _ => break,
            }
        }
        Err(self.err(ErrorCode::InvalidPerlOp, &t[..pos]))
    }

    /// Go's `parseRightParen`.
    fn parse_right_paren(&mut self) -> Result<(), SyntaxError> {
        let Some(k) = self
            .stack
            .iter()
            .rposition(|item| matches!(item, Item::Paren { .. }))
        else {
            // Go collapses the expression, checking its limits, first.
            let items = std::mem::take(&mut self.stack);
            self.collapse(items)?;
            return Err(self.err(ErrorCode::UnexpectedParen, self.whole));
        };
        let items = self.stack.split_off(k + 1);
        let Some(Item::Paren { cap, saved }) = self.stack.pop() else {
            unreachable!("paren");
        };
        self.bars.pop();
        // Restore flags at time of paren.
        self.flags = saved;
        let Collapsed {
            mut hir,
            mut height,
            prod,
            mut size,
            mut runes,
            ..
        } = self.collapse(items)?;
        if let Some(index) = cap {
            // A capture reuses the paren's node.
            height += 1;
            size += 2;
            runes = 0;
            hir = Hir::capture(hir::Capture {
                index,
                name: None,
                sub: Box::new(hir),
            });
        }
        self.add_runes(runes)?;
        self.stack.push(Item::Atom {
            hir,
            height,
            prod,
            size,
            kind: Kind::Other,
            runes,
        });
        self.check_size(size, None)?;
        Ok(())
    }

    /// Go's `repeat`: applies the repetition with counts `min` and `max`
    /// (-1 for none), a `{...}` operator if `counted`, at `before` and
    /// ending at `after` to the atom on top of the stack, returning the
    /// end of the operator including a `?` that makes it non-greedy.
    fn repeat(
        &mut self,
        (min, max): (i64, i64),
        counted: bool,
        before: usize,
        mut after: usize,
        last_repeat: Option<usize>,
    ) -> Result<usize, SyntaxError> {
        let whole = self.whole;
        let mut nongreedy = self.flags.nongreedy;
        if whole.as_bytes().get(after) == Some(&b'?') {
            after += 1;
            nongreedy = !nongreedy;
        }
        if let Some(last) = last_repeat {
            // In Perl it is not allowed to stack repetition operators.
            return Err(self.err(ErrorCode::InvalidRepeatOp, &whole[last..after]));
        }
        let Some(Item::Atom {
            size, kind, runes, ..
        }) = self.stack.last_mut()
        else {
            return Err(self.err(ErrorCode::MissingRepeatArgument, &whole[before..after]));
        };
        *size = repeat_size(min, max, *size);
        *kind = Kind::Other;
        *runes = 0;
        let size = *size;
        self.nodes += 1;
        let n = if max == -1 { min } else { max };
        self.check_size(size, counted.then_some(n))?;
        let Some(Item::Atom {
            hir, height, prod, ..
        }) = self.stack.last_mut()
        else {
            unreachable!("atom");
        };
        if counted {
            let m = if max < 0 { min } else { max } as u32;
            *prod = if m == 0 {
                0
            } else {
                m.saturating_mul((*prod).max(1))
            };
            if (min >= 2 || max >= 2) && *prod > MAX_REPEAT {
                return Err(SyntaxError::new(
                    ErrorCode::InvalidRepeatSize,
                    &whole[before..after],
                ));
            }
        }
        let sub = std::mem::replace(hir, Hir::empty());
        *hir = Hir::repetition(hir::Repetition {
            min: min as u32,
            max: u32::try_from(max).ok(),
            greedy: !nongreedy,
            sub: Box::new(sub),
        });
        *height += 1;
        if *height > MAX_HEIGHT {
            return Err(SyntaxError::new(ErrorCode::NestingDepth, whole));
        }
        Ok(after)
    }

    /// Parses an escape outside a class, returning the length consumed.
    fn parse_backslash(&mut self, t: &str) -> Result<usize, SyntaxError> {
        let b = t.as_bytes();
        if b.len() >= 2 {
            let look = match b[1] {
                b'A' => Some(Look::Start),
                b'b' => Some(Look::WordAscii),
                b'B' => Some(Look::WordAsciiNegate),
                b'z' => Some(Look::End),
                b'C' => return Err(self.err(ErrorCode::InvalidEscape, &t[..2])),
                b'Q' => {
                    // \Q ... \E: the ... is always literals.
                    let rest = &t[2..];
                    let (lit_text, n) = match rest.find(r"\E") {
                        Some(k) => (&rest[..k], 2 + k + 2),
                        None => (rest, t.len()),
                    };
                    for c in lit_text.chars() {
                        self.literal(c as u32)?;
                    }
                    return Ok(n);
                }
                _ => None,
            };
            if let Some(look) = look {
                self.push_atom(Hir::look(look), 0)?;
                return Ok(2);
            }
        }
        if let Some((class, n)) = self.parse_unicode_class(t)? {
            self.push_node(class.1.clone(), 2 * class.0.len(), Kind::Class)?;
            return Ok(n);
        }
        if let Some(group) = perl_group(t) {
            let class = clean_class(self.group(group));
            self.push_class(&class)?;
            return Ok(2);
        }
        let (c, n) = self.parse_escape(t)?;
        self.literal(c)?;
        Ok(n)
    }

    /// Go's `parseEscape`: the character an escape at the start of `s`
    /// stands for and the length of the escape.
    fn parse_escape(&self, s: &str) -> Result<(u32, usize), SyntaxError> {
        let mut pos = 1;
        if s.len() == 1 {
            return Err(self.err(ErrorCode::TrailingBackslash, ""));
        }
        let (c, n) = next_rune(&s[pos..]);
        pos += n;
        let digit = |pos: usize| s.as_bytes().get(pos).filter(|b| (b'0'..=b'7').contains(b));
        let invalid = |pos: usize| Err(SyntaxError::new(ErrorCode::InvalidEscape, &s[..pos]));
        match char::from_u32(c).unwrap_or('\u{FFFD}') {
            '1'..='7' | '0' => {
                // A single non-zero digit is a backreference; not supported.
                if c != '0' as u32 && digit(pos).is_none() {
                    return invalid(pos);
                }
                // Consume up to three octal digits; already have one.
                let mut r = c - '0' as u32;
                for _ in 1..3 {
                    let Some(d) = digit(pos) else { break };
                    r = r * 8 + u32::from(d - b'0');
                    pos += 1;
                }
                Ok((r, pos))
            }
            'x' => {
                if pos == s.len() {
                    return invalid(pos);
                }
                let (c, n) = next_rune(&s[pos..]);
                pos += n;
                if c == '{' as u32 {
                    // Any number of digits in braces.
                    let mut nhex = 0;
                    let mut r: u32 = 0;
                    loop {
                        if pos == s.len() {
                            return invalid(pos);
                        }
                        let (c, n) = next_rune(&s[pos..]);
                        pos += n;
                        if c == '}' as u32 {
                            break;
                        }
                        let Some(v) = unhex(c) else {
                            return invalid(pos);
                        };
                        r = r * 16 + v;
                        if r > 0x10FFFF {
                            return invalid(pos);
                        }
                        nhex += 1;
                    }
                    if nhex == 0 {
                        return invalid(pos);
                    }
                    return Ok((r, pos));
                }
                // Easy case: two hex digits.
                let x = unhex(c);
                let (c, n) = next_rune(&s[pos..]);
                pos += n;
                match (x, unhex(c)) {
                    (Some(x), Some(y)) => Ok((x * 16 + y, pos)),
                    _ => invalid(pos),
                }
            }
            'a' => Ok((7, pos)),
            'f' => Ok((12, pos)),
            'n' => Ok((10, pos)),
            'r' => Ok((13, pos)),
            't' => Ok((9, pos)),
            'v' => Ok((11, pos)),
            _ => {
                if c < 0x80 && !is_alnum(c) {
                    // Escaped non-word characters are always themselves.
                    return Ok((c, pos));
                }
                invalid(pos)
            }
        }
    }

    /// Go's `parseUnicodeClass`: the (clean) code points and IR of a `\p`
    /// or `\P` class at the start of `s` and its length, or `None` if `s`
    /// doesn't start with one.
    #[allow(clippy::type_complexity)]
    fn parse_unicode_class(
        &mut self,
        s: &str,
    ) -> Result<Option<(Rc<(Class, Hir)>, usize)>, SyntaxError> {
        let b = s.as_bytes();
        if b.len() < 2 || b[0] != b'\\' || (b[1] != b'p' && b[1] != b'P') {
            return Ok(None);
        }
        let mut negate = b[1] == b'P';
        let (c, n) = next_rune(&s[2..]);
        let (seq, mut name) = if c != '{' as u32 {
            // Single-letter name.
            (&s[..2 + n], &s[2..2 + n])
        } else {
            // Name is in braces.
            let Some(end) = s.find('}') else {
                return Err(self.err(ErrorCode::InvalidCharRange, s));
            };
            (&s[..end + 1], &s[3..end])
        };
        // Group can have leading negation too.
        if let Some(rest) = name.strip_prefix('^') {
            negate = !negate;
            name = rest;
        }
        let name = canonical_name(name);
        let Some((table, fold, tnegate)) = gounicode::unicode_class(&name) else {
            return Err(self.err(ErrorCode::InvalidCharRange, seq));
        };
        let key = (name, self.flags.fold && fold, negate != tnegate);
        if let Some(class) = self.unicode_classes.get(&key) {
            return Ok(Some((class.clone(), seq.len())));
        }
        let mut class = gounicode::table_ranges(table);
        if key.1 {
            class = fold_class(&class);
        }
        if key.2 {
            class = negate_class(&class);
        }
        let hir = class_hir(&class);
        let class = Rc::new((class, hir));
        self.unicode_classes.insert(key, class.clone());
        Ok(Some((class, seq.len())))
    }

    /// Go's `parseClass`: returns the length of `s` consumed.
    fn parse_class(&mut self, s: &str) -> Result<usize, SyntaxError> {
        let mut pos = 1;
        // Go's Perl flags include ClassNL, so a negated class can match
        // a newline.
        let negate = s.as_bytes().get(1) == Some(&b'^');
        if negate {
            pos += 1;
        }
        let mut class = Class::new();
        let mut first = true;
        loop {
            let t = &s[pos..];
            if !t.is_empty() && t.as_bytes()[0] == b']' && !first {
                break;
            }
            first = false;
            // Look for POSIX [:alnum:] etc.
            if t.len() > 2
                && t.starts_with("[:")
                && let Some(i) = t[2..].find(":]")
            {
                let name = &t[..i + 4];
                let Some(group) = posix_group(name) else {
                    return Err(self.err(ErrorCode::InvalidCharRange, name));
                };
                class.extend(self.group(group));
                pos += name.len();
                continue;
            }
            // Look for Unicode character group like \p{Han}.
            if let Some((c, n)) = self.parse_unicode_class(t)? {
                class.extend_from_slice(&c.0);
                pos += n;
                continue;
            }
            // Look for Perl character class symbols.
            if let Some(group) = perl_group(t) {
                class.extend(self.group(group));
                pos += 2;
                continue;
            }
            // Single character or simple range.
            let (lo, n) = self.parse_class_char(t, s)?;
            let mut hi = lo;
            let mut n = n;
            let rest = &t[n..];
            // [a-] means (a|-) so check for final ].
            if rest.len() >= 2 && rest.as_bytes()[0] == b'-' && rest.as_bytes()[1] != b']' {
                let (c, m) = self.parse_class_char(&rest[1..], s)?;
                hi = c;
                n += 1 + m;
                if hi < lo {
                    return Err(self.err(ErrorCode::InvalidCharRange, &t[..n]));
                }
            }
            if self.flags.fold {
                append_folded_range(&mut class, lo, hi);
            } else {
                class.push((lo, hi));
            }
            pos += n;
        }
        let mut class = clean_class(class);
        if negate {
            class = negate_class(&class);
        }
        self.push_class(&class)?;
        Ok(pos + 1)
    }

    /// Go's `parseClassChar`.
    fn parse_class_char(&self, s: &str, whole_class: &str) -> Result<(u32, usize), SyntaxError> {
        if s.is_empty() {
            return Err(self.err(ErrorCode::MissingBracket, whole_class));
        }
        if s.as_bytes()[0] == b'\\' {
            return self.parse_escape(s);
        }
        Ok(next_rune(s))
    }
}

/// Whether `items` ends in two literals, which Go's `maybeConcat` merges.
fn two_literals(items: &[Item]) -> bool {
    let literal = |item: &Item| {
        matches!(
            item,
            Item::Atom {
                kind: Kind::Literal,
                ..
            }
        )
    };
    matches!(items, [.., a, b] if literal(a) && literal(b))
}

/// A group (or the whole expression) collapsed.
struct Collapsed {
    hir: Hir,
    height: u32,
    /// See [`Item::Atom`].
    prod: u32,
    /// Go's `calcSize`, without the factoring of alternations Go does
    /// first.
    size: i64,
    /// The number of nodes Go would create.
    nodes: i64,
    /// The runes Go counts again pushing its concatenations and
    /// alternation when they're a single literal or class.
    repushed: usize,
    /// The runes of the result if it's a single literal or class.
    runes: usize,
}

/// Joins the items of a group (or the whole expression).
fn collapse(items: Vec<Item>) -> Collapsed {
    let mut c = Collapsed {
        hir: Hir::empty(),
        height: 0,
        prod: 0,
        size: 0,
        nodes: 0,
        repushed: 0,
        runes: 0,
    };
    let mut alts = Vec::new();
    let mut atoms = 0;
    // The number of alternatives Go keeps, after merging adjacent ones
    // that are each a literal character or class into one class (Go's
    // `swapVerticalBar`), and whether the last is such a class.
    let mut kept = 0;
    let mut last_class = false;
    let mut items = items.into_iter();
    loop {
        // An alternative.
        let mut concat = Vec::new();
        let mut size = 0;
        let mut runes = 0;
        let mut kinds = Vec::new();
        let mut bar = false;
        for item in items.by_ref() {
            match item {
                Item::Atom {
                    hir,
                    height,
                    prod,
                    size: s,
                    kind,
                    runes: r,
                } => {
                    concat.push(hir);
                    size += s;
                    runes += r;
                    kinds.push(kind);
                    c.height = c.height.max(height);
                    c.prod = c.prod.max(prod);
                    atoms += 1;
                }
                Item::Bar => {
                    bar = true;
                    break;
                }
                Item::Paren { .. } => unreachable!("paren in group"),
            }
        }
        alts.push(Hir::concat(concat));
        // Go makes a concatenation of two or more, or an empty match for
        // none, and pushes it, but merges a run of literal characters
        // into one node first.
        c.nodes += i64::from(kinds.len() != 1);
        let one_literal = kinds.len() > 1 && kinds.iter().all(|&k| k == Kind::Literal);
        if kinds.len() == 1 || one_literal {
            c.repushed += runes;
        }
        let class = kinds.len() == 1 && kinds[0].is_char_class();
        if class && last_class {
            // Merged into the preceding alternative, reusing its node.
            c.nodes -= 1;
        } else {
            kept += 1;
            c.size += size.max(1);
            c.runes = if kinds.len() == 1 || one_literal {
                runes
            } else {
                0
            };
        }
        last_class = class;
        if !bar {
            break;
        }
    }
    if atoms > 1 {
        c.height += 1;
    }
    if alts.len() > 1 {
        c.height += 1;
        c.hir = Hir::alternation(alts);
    } else {
        c.hir = alts.pop().expect("one");
    }
    if kept > 1 {
        c.nodes += 1;
        c.size += kept - 1;
        c.runes = 0;
    } else {
        // Go pushes the single alternative again.
        c.repushed += c.runes;
    }
    c
}

/// Go's `parseRepeat`: the counts of a `{min,max}` at the start of `s`
/// (max is -1 for `{min,}`, and min is -1 if a count is too big) and its
/// length.
fn parse_repeat(s: &str) -> Option<(i64, i64, usize)> {
    let b = s.as_bytes();
    let mut pos = 1;
    let (mut min, n) = parse_int(&b[pos..])?;
    pos += n;
    let max;
    if *b.get(pos)? == b',' {
        pos += 1;
        if *b.get(pos)? == b'}' {
            max = -1;
        } else {
            let (m, n) = parse_int(&b[pos..])?;
            pos += n;
            max = m;
            if max < 0 {
                // parse_int found too big a number.
                min = -1;
            }
        }
    } else {
        max = min;
    }
    if *b.get(pos)? != b'}' {
        return None;
    }
    Some((min, max, pos + 1))
}

/// Go's `parseInt`: a decimal number at the start of `b` without leading
/// zeros (-1 if it's too big) and its length.
fn parse_int(b: &[u8]) -> Option<(i64, usize)> {
    if b.first().is_none_or(|c| !c.is_ascii_digit()) {
        return None;
    }
    // Disallow leading zeros.
    if b.len() >= 2 && b[0] == b'0' && b[1].is_ascii_digit() {
        return None;
    }
    let n = b.iter().take_while(|c| c.is_ascii_digit()).count();
    let mut v: i64 = 0;
    for &c in &b[..n] {
        if v >= 100_000_000 {
            v = -1;
            break;
        }
        v = v * 10 + i64::from(c - b'0');
    }
    Some((v, n))
}

/// A Perl or POSIX class (Go's `charGroup`): whether it's negated and
/// its code points.
type Group = (bool, &'static [(u32, u32)]);

/// Go's `perlGroup`: the Perl class escape at the start of `s`.
fn perl_group(s: &str) -> Option<Group> {
    const DIGIT: &[(u32, u32)] = &[(0x30, 0x39)];
    const SPACE: &[(u32, u32)] = &[(0x9, 0xA), (0xC, 0xD), (0x20, 0x20)];
    const WORD: &[(u32, u32)] = &[(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)];
    let b = s.as_bytes();
    if b.len() < 2 || b[0] != b'\\' {
        return None;
    }
    Some(match b[1] {
        b'd' => (false, DIGIT),
        b'D' => (true, DIGIT),
        b's' => (false, SPACE),
        b'S' => (true, SPACE),
        b'w' => (false, WORD),
        b'W' => (true, WORD),
        _ => return None,
    })
}

/// Go's `posixGroup`: the POSIX class `name` (e.g., `[:^alpha:]`).
fn posix_group(name: &str) -> Option<Group> {
    let inner = name.strip_prefix("[:")?.strip_suffix(":]")?;
    let (negate, inner) = match inner.strip_prefix('^') {
        Some(rest) => (true, rest),
        None => (false, inner),
    };
    let class: &'static [(u32, u32)] = match inner {
        "alnum" => &[(0x30, 0x39), (0x41, 0x5A), (0x61, 0x7A)],
        "alpha" => &[(0x41, 0x5A), (0x61, 0x7A)],
        "ascii" => &[(0x0, 0x7F)],
        "blank" => &[(0x9, 0x9), (0x20, 0x20)],
        "cntrl" => &[(0x0, 0x1F), (0x7F, 0x7F)],
        "digit" => &[(0x30, 0x39)],
        "graph" => &[(0x21, 0x7E)],
        "lower" => &[(0x61, 0x7A)],
        "print" => &[(0x20, 0x7E)],
        "punct" => &[(0x21, 0x2F), (0x3A, 0x40), (0x5B, 0x60), (0x7B, 0x7E)],
        "space" => &[(0x9, 0xD), (0x20, 0x20)],
        "upper" => &[(0x41, 0x5A)],
        "word" => &[(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)],
        "xdigit" => &[(0x30, 0x39), (0x41, 0x46), (0x61, 0x66)],
        _ => return None,
    };
    Some((negate, class))
}

/// Go's `canonicalName`: a leading uppercase letter, then lowercase
/// letters, without underscores, spaces, and hyphens.
fn canonical_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut first = true;
    for c in name.chars() {
        match c {
            '_' | '-' | ' ' => {}
            c if first => {
                out.push(c.to_ascii_uppercase());
                first = false;
            }
            c => out.push(c.to_ascii_lowercase()),
        }
    }
    out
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
        // Runes: 684 ranges in \pL, more folded.
        assert!(!large(&r"\pL".repeat(24528)));
        assert!(large(&r"\pL".repeat(24529)));
        assert!(!large(&format!("(?i){}", r"\pL".repeat(24492))));
        assert!(large(&format!("(?i){}", r"\pL".repeat(24493))));
        // Size.
        assert!(!large(&"a{1000}".repeat(3355)));
        assert!(large(&"a{1000}".repeat(3356)));
        assert!(large(&format!("{}a{{1000}})", "a{1000}".repeat(3355))));
        // Size, once the node count reaches Go's limit.
        assert!(!large(&"ab*".repeat(1118480)));
        assert!(large(&"ab*".repeat(1118481)));
        // The first error Go finds.
        assert!(large(&format!("{})", r"\pL".repeat(24529))));
    }

    fn submatch(expr: &str, s: &str) -> Option<Vec<String>> {
        let re = Regexp::compile(expr).unwrap_or_else(|err| panic!("{expr}: {err}"));
        re.find_submatch(s)
            .map(|m| m.into_iter().map(str::to_string).collect())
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
            // Go's Unicode 17 tables, not the regex crate's.
            (r"\p{Lu}", "\u{A7CE}", Some(vec!["\u{A7CE}"])),
            (r"\p{Latin}", "\u{A7CE}", Some(vec!["\u{A7CE}"])),
            (r"\pL", "\u{A7DD}", None),
            (r"\p{Cn}", "\u{A7DD}", Some(vec!["\u{A7DD}"])),
            (r"\p{Assigned}", "\u{A7DD}", None),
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
        for (name, ..) in gounicode::tables::UNICODE_CLASSES {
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
