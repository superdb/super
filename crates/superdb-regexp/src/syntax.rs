//! Go's `regexp/syntax`: `Parse(pattern, syntax.Perl)` (the flags Go's
//! `regexp.Compile` uses), with Go's errors, and `Regexp.Simplify`.
//!
//! Go's parser shapes the tree as it goes: it merges adjacent literals,
//! turns a class of one character into a literal, and factors alternations
//! (`fo|fa` is `f[ao]`, and `a|a` is `a`), and its limits on the size of a
//! pattern (`expression too large`) and its nesting (`expression nests too
//! deeply`) count the nodes it allocates, merges and reuses.  So this is a
//! port of Go's parser, function by function (Go: `src/regexp/syntax/`
//! `parse.go`, `simplify.go`, and `Regexp.Equal` in `regexp.go`,
//! BSD-licensed, copyright The Go Authors).  Its nodes live in an arena and
//! refer to each other by index, so Go's pointer sharing (`Simplify`
//! repeats a node) and its free list (whose allocation count gates the size
//! and height limits) carry over.
//!
//! Go's Unicode tables (for `\p{...}`) and its simple case folding
//! (`unicode.SimpleFold`) are generated from Go 1.27's (Unicode 17.0), in
//! [`unicode`](crate::unicode).  A class's characters matter where a class
//! of one character becomes a literal, where the factoring compares
//! classes, where the optimizer turns a pattern into a string match, and
//! of course in matching.
//!
//! The parse tree is used three ways:
//!
//! - [`check`] gives Go's error for a pattern (the compiler's semantic
//!   pass).
//! - [`parse`] gives the top of the simplified tree as a [`Node`] (the
//!   optimizer, as Go's `stringMatchOf` and `regexpPrefix` look at it).
//! - [`translate`] gives the tree as the `regex-syntax` crate's high-level
//!   IR ([`Hir`]), which [`Regexp`](crate::Regexp) compiles (the runtime):
//!   - `\d`, `\s`, `\w` and `\b` are ASCII in Go (and `\s` excludes
//!     `\v`), so they become ASCII classes and ASCII word boundaries.
//!   - Every class (`[...]`, `\pN`, `\p{Name}`, `\d`, `[:alpha:]`) is the
//!     set of code points Go computes, so it doesn't depend on the regex
//!     crates' Unicode version (or their `\p{Greek}`, which is the script
//!     extension, not the script).  Each `\p` class is computed once per
//!     pattern.
//!   - Case folding (`(?i)`) is Go's too, with `unicode.SimpleFold`'s
//!     orbits: a folded literal becomes the class of its orbit, and
//!     classes are folded as Go folds them (e.g., `(?i)\w` matches U+212A,
//!     the Kelvin sign, and `(?i)\p{Lo}` isn't folded at all).
//!   - `(?m)`, `(?s)` and `(?U)` are applied as Go's parser applies them,
//!     to each `^`, `$`, `.` and repetition.
//!   - Capture groups are unnamed in the IR: Go allows names the regex
//!     crates don't (e.g., a leading digit) and duplicates, so the names
//!     are kept apart, in [`Translated::names`].

use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;

use regex_syntax::hir::{self, Hir, Look};

use crate::unicode;

/// Runs `f` on a stack with room to recurse.
fn grow<R>(f: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(128 << 10, 4 << 20, f)
}

/// A node of Go's simplified `syntax.Regexp`, as far as the optimizer
/// looks: a concatenation at the top, and the operand of a star in it.
#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    /// `OpBeginText`.
    BeginText,
    /// `OpEndText`.
    EndText,
    /// `OpAnyChar` (`nl`) or `OpAnyCharNotNL`.
    AnyChar { nl: bool },
    /// `OpLiteral`: its runes (which may be surrogates, as Go's runes
    /// may), with whether its `FoldCase` flag is set.
    Literal { runes: Vec<i32>, fold: bool },
    /// `OpStar`, with whether its `NonGreedy` flag is set.
    Star(Box<Node>, bool),
    /// `OpConcat`.
    Concat(Vec<Node>),
    /// `OpEmptyMatch`.
    Empty,
    /// Anything else, or anything below what's looked at.
    Other,
}

/// Checks `pattern` as Go's `syntax.Parse(pattern, syntax.Perl)` does,
/// returning Go's error if Go rejects it.
pub fn check(pattern: &str) -> Result<(), SyntaxError> {
    Parser::new(PERL).parse_whole(pattern).map(|_| ())
}

/// The number of capture groups in `pattern` (Go's `Regexp.MaxCap` of
/// the parsed pattern), or Go's error.
pub fn num_captures(pattern: &str) -> Result<usize, SyntaxError> {
    let mut p = Parser::new(PERL);
    p.parse_whole(pattern)?;
    Ok(p.names.len() - 1)
}

/// Returns Go's simplified tree for `pattern`, or Go's error, in the form
/// of `tests/goregexp/main.go`, for comparing with Go.
#[doc(hidden)]
pub fn dump(pattern: &str) -> String {
    let mut p = Parser::new(PERL);
    match p.parse_whole(pattern) {
        Ok(re) => {
            let re = p.simplify(re);
            let mut out = String::new();
            p.dump(re, &mut out);
            out
        }
        Err(err) => format!("err {err}"),
    }
}

/// Returns `pattern` as Go's `syntax.Parse(pattern, syntax.Perl)` and
/// `Simplify` give it, or `None` if Go's parser rejects it.
pub fn parse(pattern: &str) -> Option<Node> {
    let mut p = Parser::new(PERL);
    let re = p.parse_whole(pattern).ok()?;
    let re = p.simplify(re);
    Some(p.node(re, 0))
}

/// Go's `expr.ParseLiteral` (in `runtime/sam/expr/filter.go`): if
/// `pattern`, as Go's `syntax.Parse(pattern, syntax.Perl)` gives it
/// (not simplified), matches just a literal string, such as `foo`, or a
/// literal ignoring case, such as `(?i)foo`, returns the literal and
/// whether case is ignored.  A literal holding U+FFFD isn't one.
pub fn parse_literal(pattern: &str) -> Option<(String, bool)> {
    let mut p = Parser::new(PERL);
    let id = p.parse_whole(pattern).ok()?;
    let re = &p.res[id];
    if re.op != Op::Literal || re.rune.contains(&0xfffd) {
        return None;
    }
    // Go's string([]rune) makes U+FFFD of a rune that isn't a character
    // (e.g., a surrogate).
    let lit = re
        .rune
        .iter()
        .map(|&r| {
            u32::try_from(r)
                .ok()
                .and_then(char::from_u32)
                .unwrap_or('\u{fffd}')
        })
        .collect();
    Some((lit, re.flags & FOLD_CASE != 0))
}

/// A Go pattern translated for the `regex-automata` crate.
pub struct Translated {
    /// The expression.
    pub hir: Hir,
    /// The name of each capture group, "" for an unnamed one, with the
    /// whole match (group 0) first (Go's `SubexpNames`).
    pub names: Vec<String>,
}

/// Parses `pattern` as Go's `regexp.Compile` does (`syntax.Parse` with the
/// `Perl` flags), translating it for the `regex-automata` crate.  The tree
/// translated is the parsed one, before `Simplify`, which matches the same
/// strings with the same groups.
pub fn translate(pattern: &str) -> Result<Translated, SyntaxError> {
    let mut p = Parser::new(PERL);
    let re = p.parse_whole(pattern)?;
    let hir = p.hir(re);
    Ok(Translated {
        hir,
        names: p.names,
    })
}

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

/// Go's `syntax.Error`.  (Go's `ErrInvalidCharClass` and, since a Rust
/// string is valid UTF-8, `ErrInvalidUTF8` are never returned.)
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

/// An error about the whole pattern: Go's `ErrLarge` and
/// `ErrNestingDepth` panics, which `parse` recovers as errors about the
/// whole pattern, and `ErrMissingParen` and `ErrUnexpectedParen`, which
/// quote it.  [`Parser::parse_whole`] fills in the pattern.
fn whole(code: ErrorCode) -> SyntaxError {
    SyntaxError::new(code, "")
}

type Flags = u16;

const FOLD_CASE: Flags = 1;
const CLASS_NL: Flags = 1 << 2;
const DOT_NL: Flags = 1 << 3;
const ONE_LINE: Flags = 1 << 4;
const NON_GREEDY: Flags = 1 << 5;
const PERL_X: Flags = 1 << 6;
const UNICODE_GROUPS: Flags = 1 << 7;
const WAS_DOLLAR: Flags = 1 << 8;
const PERL: Flags = CLASS_NL | ONE_LINE | PERL_X | UNICODE_GROUPS;

const MAX_RUNE: i32 = 0x10FFFF;
const MIN_FOLD: i32 = 0x0041;
const MAX_FOLD: i32 = 0x1e943;
const MAX_SIZE: i64 = (128 << 20) / 40;
const MAX_RUNES: usize = (128 << 20) / 4;
const MAX_HEIGHT: i32 = 1000;

/// Go's `syntax.Op`, in its order (the parser compares ops).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Op {
    NoMatch = 1,
    EmptyMatch,
    Literal,
    CharClass,
    AnyCharNotNL,
    AnyChar,
    BeginLine,
    EndLine,
    BeginText,
    EndText,
    WordBoundary,
    NoWordBoundary,
    Capture,
    Star,
    Plus,
    Quest,
    Repeat,
    Concat,
    Alternate,
    /// Go's `opLeftParen`, where the pseudo-ops start.
    LeftParen = 128,
    VerticalBar,
}

type Id = usize;

/// Go's `syntax.Regexp`.
#[derive(Clone)]
struct Re {
    op: Op,
    flags: Flags,
    sub: Vec<Id>,
    rune: Vec<i32>,
    min: i32,
    max: i32,
    cap: i32,
    name: String,
}

impl Re {
    fn new(op: Op) -> Re {
        Re {
            op,
            flags: 0,
            sub: Vec::new(),
            rune: Vec::new(),
            min: 0,
            max: 0,
            cap: 0,
            name: String::new(),
        }
    }
}

type R<T> = Result<T, SyntaxError>;

/// A map from node to value, as a vector indexed by node.
struct IdMap<T>(Vec<Option<T>>);

impl<T> Default for IdMap<T> {
    fn default() -> Self {
        IdMap(Vec::new())
    }
}

impl<T: Copy> IdMap<T> {
    fn get(&self, id: Id) -> Option<T> {
        self.0.get(id).copied().flatten()
    }

    fn insert(&mut self, id: Id, v: T) {
        if id >= self.0.len() {
            self.0.resize_with(id + 1, || None);
        }
        self.0[id] = Some(v);
    }

    fn remove(&mut self, id: Id) {
        if let Some(v) = self.0.get_mut(id) {
            *v = None;
        }
    }
}

struct Parser {
    flags: Flags,
    stack: Vec<Id>,
    free: Vec<Id>,
    num_cap: i32,
    res: Vec<Re>,
    num_regexp: i32,
    num_runes: usize,
    repeats: i64,
    /// Go's `height` and `size` maps, keyed by node, by index here (the
    /// ids are dense): `None` until Go would make the map.
    height: Option<IdMap<i32>>,
    size: Option<IdMap<i64>>,
    /// The name of each capture group, "" for an unnamed one, with the
    /// whole match (group 0) first.
    names: Vec<String>,
    /// The `\p` tables looked up so far, by canonical name and whether
    /// they're case folded, since folding one is expensive and a pattern
    /// may repeat it many times.
    unicode_tables: HashMap<(String, bool), Rc<[i32]>>,
}

impl Parser {
    fn new(flags: Flags) -> Parser {
        Parser {
            flags,
            stack: Vec::new(),
            free: Vec::new(),
            num_cap: 0,
            res: Vec::new(),
            num_regexp: 0,
            num_runes: 0,
            repeats: 0,
            height: None,
            size: None,
            names: vec![String::new()],
            unicode_tables: HashMap::new(),
        }
    }

    /// Go's `parse`: parses all of `s`, with the errors about the whole
    /// pattern quoting it.
    fn parse_whole(&mut self, s: &str) -> R<Id> {
        grow(|| self.parse(s)).map_err(|mut err| {
            if matches!(
                err.code,
                ErrorCode::Large
                    | ErrorCode::NestingDepth
                    | ErrorCode::MissingParen
                    | ErrorCode::UnexpectedParen
            ) {
                err.expr = s.to_string();
            }
            err
        })
    }

    fn op_of(&self, id: Id) -> Op {
        self.res[id].op
    }

    fn new_regexp(&mut self, op: Op) -> Id {
        if let Some(id) = self.free.pop() {
            self.res[id] = Re::new(op);
            id
        } else {
            self.res.push(Re::new(op));
            self.num_regexp += 1;
            self.res.len() - 1
        }
    }

    fn reuse(&mut self, id: Id) {
        if let Some(h) = &mut self.height {
            h.remove(id);
        }
        self.free.push(id);
    }

    fn check_limits(&mut self, id: Id) -> R<()> {
        if self.num_runes > MAX_RUNES {
            return Err(whole(ErrorCode::Large));
        }
        self.check_size(id)?;
        self.check_height(id)
    }

    fn check_size(&mut self, id: Id) -> R<()> {
        if self.size.is_none() {
            // Go doesn't track sizes until the number of nodes times the
            // product of the repetitions might be over budget.
            if self.repeats == 0 {
                self.repeats = 1;
            }
            let re = &self.res[id];
            if re.op == Op::Repeat {
                let mut n = re.max;
                if n == -1 {
                    n = re.min;
                }
                if n <= 0 {
                    n = 1;
                }
                if n as i64 > MAX_SIZE / self.repeats {
                    self.repeats = MAX_SIZE;
                } else {
                    self.repeats *= n as i64;
                }
            }
            if (self.num_regexp as i64) < MAX_SIZE / self.repeats {
                return Ok(());
            }
            self.size = Some(IdMap::default());
            for re in self.stack.clone() {
                self.check_size(re)?;
            }
        }
        if self.calc_size(id, true) > MAX_SIZE {
            return Err(whole(ErrorCode::Large));
        }
        Ok(())
    }

    fn calc_size(&mut self, id: Id, force: bool) -> i64 {
        grow(|| {
            if !force && let Some(size) = self.size.as_ref().and_then(|m| m.get(id)) {
                return size;
            }
            let re = &self.res[id];
            let (op, min, max, nrune) = (re.op, re.min as i64, re.max as i64, re.rune.len());
            let nsub = re.sub.len();
            // The subs are read by index, not copied: a concatenation's
            // size is recalculated each time something is pushed onto it.
            let sum_subs = |p: &mut Parser| {
                (0..nsub).fold(0i64, |s, i| {
                    let sub = p.res[id].sub[i];
                    s.saturating_add(p.calc_size(sub, false))
                })
            };
            let size: i64 = match op {
                Op::Literal => nrune as i64,
                // Star can be 1+ or 2+; assume 2 pessimistically.
                Op::Capture | Op::Star => 2i64.saturating_add(sum_subs(self)),
                Op::Plus | Op::Quest => 1i64.saturating_add(sum_subs(self)),
                Op::Concat => sum_subs(self),
                Op::Alternate => {
                    let mut s = sum_subs(self);
                    if nsub > 1 {
                        s = s.saturating_add(nsub as i64 - 1);
                    }
                    s
                }
                Op::Repeat => {
                    let sub = sum_subs(self);
                    if max == -1 {
                        if min == 0 {
                            2i64.saturating_add(sub)
                        } else {
                            1i64.saturating_add(min.saturating_mul(sub))
                        }
                    } else {
                        // x{2,5} = xx(x(x(x)?)?)?
                        max.saturating_mul(sub).saturating_add(max - min)
                    }
                }
                _ => 0,
            };
            let size = size.max(1);
            if let Some(m) = &mut self.size {
                m.insert(id, size);
            }
            size
        })
    }

    fn check_height(&mut self, id: Id) -> R<()> {
        if self.num_regexp < MAX_HEIGHT {
            return Ok(());
        }
        if self.height.is_none() {
            self.height = Some(IdMap::default());
            for re in self.stack.clone() {
                self.check_height(re)?;
            }
        }
        if self.calc_height(id, true) > MAX_HEIGHT {
            return Err(whole(ErrorCode::NestingDepth));
        }
        Ok(())
    }

    fn calc_height(&mut self, id: Id, force: bool) -> i32 {
        grow(|| {
            if !force && let Some(h) = self.height.as_ref().and_then(|m| m.get(id)) {
                return h;
            }
            let mut h = 1;
            for i in 0..self.res[id].sub.len() {
                let sub = self.res[id].sub[i];
                h = h.max(1 + self.calc_height(sub, false));
            }
            if let Some(m) = &mut self.height {
                m.insert(id, h);
            }
            h
        })
    }

    // Parse stack manipulation.

    /// Pushes `id` onto the parse stack, unless it's merged into the
    /// literal on top, and returns whether it was pushed.
    fn push(&mut self, id: Id) -> R<bool> {
        self.num_runes += self.res[id].rune.len();
        let re = &self.res[id];
        let r = &re.rune;
        if re.op == Op::CharClass && r.len() == 2 && r[0] == r[1] {
            // Single rune.
            let r0 = r[0];
            if self.maybe_concat(r0, self.flags & !FOLD_CASE) {
                return Ok(false);
            }
            let re = &mut self.res[id];
            re.op = Op::Literal;
            re.rune.truncate(1);
            re.flags = self.flags & !FOLD_CASE;
        } else if re.op == Op::CharClass
            && r.len() == 4
            && r[0] == r[1]
            && r[2] == r[3]
            && simple_fold(r[0]) == r[2]
            && simple_fold(r[2]) == r[0]
            || re.op == Op::CharClass
                && r.len() == 2
                && r[0] + 1 == r[1]
                && simple_fold(r[0]) == r[1]
                && simple_fold(r[1]) == r[0]
        {
            // Case-insensitive rune like [Aa] or [Δδ].
            let r0 = r[0];
            if self.maybe_concat(r0, self.flags | FOLD_CASE) {
                return Ok(false);
            }
            // Rewrite as (case-insensitive) literal.
            let re = &mut self.res[id];
            re.op = Op::Literal;
            re.rune.truncate(1);
            re.flags = self.flags | FOLD_CASE;
        } else {
            // Incremental concatenation.
            self.maybe_concat(-1, 0);
        }
        self.stack.push(id);
        self.check_limits(id)?;
        Ok(true)
    }

    /// Go's incremental concatenation of literal runes into string nodes:
    /// merges the literal on top of the stack into the one below it.  If
    /// `r >= 0`, the freed node holds `r` with `flags` instead, and this
    /// reports whether it did.
    fn maybe_concat(&mut self, r: i32, flags: Flags) -> bool {
        let n = self.stack.len();
        if n < 2 {
            return false;
        }
        let re1 = self.stack[n - 1];
        let re2 = self.stack[n - 2];
        let (a, b) = (&self.res[re1], &self.res[re2]);
        if a.op != Op::Literal || b.op != Op::Literal || a.flags & FOLD_CASE != b.flags & FOLD_CASE
        {
            return false;
        }
        // Push re1 into re2.
        let runes = a.rune.clone();
        self.res[re2].rune.extend(runes);
        // Reuse re1 if possible.
        if r >= 0 {
            let re1 = &mut self.res[re1];
            re1.rune = vec![r];
            re1.flags = flags;
            return true;
        }
        self.stack.pop();
        self.reuse(re1);
        false
    }

    /// Pushes a literal for the rune `r`.
    fn literal(&mut self, mut r: i32) -> R<()> {
        let id = self.new_regexp(Op::Literal);
        self.res[id].flags = self.flags;
        if self.flags & FOLD_CASE != 0 {
            r = min_fold_rune(r);
        }
        self.res[id].rune = vec![r];
        self.push(id)?;
        Ok(())
    }

    /// Pushes a node for `op` and returns it.
    fn op(&mut self, op: Op) -> R<Id> {
        let id = self.new_regexp(op);
        self.res[id].flags = self.flags;
        // Only a class is ever merged.
        self.push(id)?;
        Ok(id)
    }

    /// Replaces the top of the stack with itself repeated.  `before` is
    /// the rest of the pattern from the operator and `after` the rest after
    /// it, and `last_repeat` is the rest from the operator before it if
    /// the item before this operator was a repetition.  Returns the rest of
    /// the pattern after any `?`.
    fn repeat<'a>(
        &mut self,
        op: Op,
        (min, max): (i32, i32),
        before: &'a str,
        mut after: &'a str,
        last_repeat: Option<&'a str>,
    ) -> R<&'a str> {
        let mut flags = self.flags;
        if self.flags & PERL_X != 0 {
            if let Some(rest) = after.strip_prefix('?') {
                after = rest;
                flags ^= NON_GREEDY;
            }
            if let Some(last) = last_repeat {
                // In Perl it is not allowed to stack repetition operators.
                let expr = &last[..last.len() - after.len()];
                return Err(SyntaxError::new(ErrorCode::InvalidRepeatOp, expr));
            }
        }
        let operator = &before[..before.len() - after.len()];
        let Some(&sub) = self.stack.last() else {
            return Err(SyntaxError::new(ErrorCode::MissingRepeatArgument, operator));
        };
        if self.op_of(sub) >= Op::LeftParen {
            return Err(SyntaxError::new(ErrorCode::MissingRepeatArgument, operator));
        }
        let id = self.new_regexp(op);
        let re = &mut self.res[id];
        re.min = min;
        re.max = max;
        re.flags = flags;
        re.sub = vec![sub];
        *self.stack.last_mut().unwrap() = id;
        self.check_limits(id)?;
        if op == Op::Repeat && (min >= 2 || max >= 2) && !self.repeat_is_valid(id, 1000) {
            return Err(SyntaxError::new(ErrorCode::InvalidRepeatSize, operator));
        }
        Ok(after)
    }

    /// Reports whether the repetitions in `id` make no more than `n`
    /// copies of the innermost thing.
    fn repeat_is_valid(&self, id: Id, mut n: i32) -> bool {
        grow(|| {
            let re = &self.res[id];
            if re.op == Op::Repeat {
                let mut m = re.max;
                if m == 0 {
                    return true;
                }
                if m < 0 {
                    m = re.min;
                }
                if m > n {
                    return false;
                }
                if m > 0 {
                    n /= m;
                }
            }
            re.sub.iter().all(|&sub| self.repeat_is_valid(sub, n))
        })
    }

    /// The index of the topmost pseudo-op on the stack plus one.
    fn above_pseudo(&self) -> usize {
        let mut i = self.stack.len();
        while i > 0 && self.op_of(self.stack[i - 1]) < Op::LeftParen {
            i -= 1;
        }
        i
    }

    /// Replaces the top of the stack (above the topmost '|' or '(') with
    /// its concatenation.
    fn concat(&mut self) -> R<()> {
        self.maybe_concat(-1, 0);
        let i = self.above_pseudo();
        let subs = self.stack.split_off(i);
        let re = if subs.is_empty() {
            self.new_regexp(Op::EmptyMatch)
        } else {
            self.collapse(subs, Op::Concat)?
        };
        self.push(re)?;
        Ok(())
    }

    /// Replaces the top of the stack (above the topmost '(') with its
    /// alternation.
    fn alternate(&mut self) -> R<()> {
        let i = self.above_pseudo();
        let subs = self.stack.split_off(i);
        // Make sure the top class is clean.  All the others already are
        // (see swap_vertical_bar).
        if let Some(&last) = subs.last() {
            self.clean_alt(last);
        }
        let re = if subs.is_empty() {
            self.new_regexp(Op::NoMatch)
        } else {
            self.collapse(subs, Op::Alternate)?
        };
        self.push(re)?;
        Ok(())
    }

    /// Cleans `id` for eventual inclusion in an alternation.
    fn clean_alt(&mut self, id: Id) {
        let re = &mut self.res[id];
        if re.op == Op::CharClass {
            clean_class(&mut re.rune);
            if re.rune == [0, MAX_RUNE] {
                re.rune.clear();
                re.op = Op::AnyChar;
            } else if re.rune == [0, '\n' as i32 - 1, '\n' as i32 + 1, MAX_RUNE] {
                re.rune.clear();
                re.op = Op::AnyCharNotNL;
            }
        }
    }

    /// Returns `op` applied to `subs`, with the subs that are themselves
    /// `op` hoisted into it.
    fn collapse(&mut self, subs: Vec<Id>, op: Op) -> R<Id> {
        if subs.len() == 1 {
            return Ok(subs[0]);
        }
        let id = self.new_regexp(op);
        let mut out = Vec::with_capacity(subs.len());
        for sub in subs {
            if self.op_of(sub) == op {
                out.extend_from_slice(&self.res[sub].sub);
                self.reuse(sub);
            } else {
                out.push(sub);
            }
        }
        if op == Op::Alternate {
            out = self.factor(out)?;
            if out.len() == 1 {
                self.reuse(id);
                return Ok(out[0]);
            }
        }
        self.res[id].sub = out;
        Ok(id)
    }

    /// Factors common prefixes from the alternation list `sub`.
    fn factor(&mut self, mut sub: Vec<Id>) -> R<Vec<Id>> {
        if sub.len() < 2 {
            return Ok(sub);
        }

        // Round 1: Factor out common literal prefixes.
        let mut str: Vec<i32> = Vec::new();
        let mut strflags: Flags = 0;
        let mut start = 0;
        let mut out = Vec::new();
        for i in 0..=sub.len() {
            let mut istr = Vec::new();
            let mut iflags = 0;
            if i < sub.len() {
                (istr, iflags) = self.leading_string(sub[i]);
                if iflags == strflags {
                    let same = str.iter().zip(&istr).take_while(|(a, b)| a == b).count();
                    if same > 0 {
                        // Matches at least one rune in the current range.
                        str.truncate(same);
                        continue;
                    }
                }
            }
            // sub[start..i] all begin with str, but sub[i] doesn't even
            // begin with str[0].
            if i == start {
                // Nothing to do: a run of length 0.
            } else if i == start + 1 {
                // Just one: don't bother factoring.
                out.push(sub[start]);
            } else {
                // Construct the factored form: prefix(suffix1|suffix2|...).
                let prefix = self.new_regexp(Op::Literal);
                self.res[prefix].flags = strflags;
                self.res[prefix].rune = str.clone();
                for s in &mut sub[start..i] {
                    *s = self.remove_leading_string(*s, str.len());
                    self.check_limits(*s)?;
                }
                let suffix = self.collapse(sub[start..i].to_vec(), Op::Alternate)?;
                let re = self.new_regexp(Op::Concat);
                self.res[re].sub = vec![prefix, suffix];
                out.push(re);
            }
            start = i;
            str = istr;
            strflags = iflags;
        }
        sub = out;

        // Round 2: Factor out common simple prefixes, just the first piece
        // of each concatenation.
        let mut start = 0;
        let mut out = Vec::new();
        let mut first: Option<Id> = None;
        for i in 0..=sub.len() {
            let mut ifirst = None;
            if i < sub.len() {
                ifirst = self.leading_regexp(sub[i]);
                if let Some(f) = first
                    && self.equal(first, ifirst)
                    // first must be a character class or a fixed repeat of
                    // a character class.
                    && (self.is_char_class(f)
                        || self.op_of(f) == Op::Repeat
                            && self.res[f].min == self.res[f].max
                            && self.is_char_class(self.res[f].sub[0]))
                {
                    continue;
                }
            }
            if i == start {
                // Nothing to do: a run of length 0.
            } else if i == start + 1 {
                // Just one: don't bother factoring.
                out.push(sub[start]);
            } else {
                // Construct the factored form: prefix(suffix1|suffix2|...).
                let prefix = first.expect("a run shares a first regexp");
                for (j, s) in sub[start..i].iter_mut().enumerate() {
                    // prefix came from sub[start].
                    let reuse = j != 0;
                    *s = self.remove_leading_regexp(*s, reuse);
                    self.check_limits(*s)?;
                }
                let suffix = self.collapse(sub[start..i].to_vec(), Op::Alternate)?;
                let re = self.new_regexp(Op::Concat);
                self.res[re].sub = vec![prefix, suffix];
                out.push(re);
            }
            start = i;
            first = ifirst;
        }
        sub = out;

        // Round 3: Collapse runs of single literals into character classes.
        let mut start = 0;
        let mut out = Vec::new();
        for i in 0..=sub.len() {
            if i < sub.len() && self.is_char_class(sub[i]) {
                continue;
            }
            // sub[i] is not a char or char class; emit a char class for
            // sub[start..i]...
            if i == start {
                // Nothing to do: a run of length 0.
            } else if i == start + 1 {
                out.push(sub[start]);
            } else {
                // Make a new char class.  Start with the most complex
                // regexp in sub[start].
                let mut max = start;
                for j in start + 1..i {
                    let (m, s) = (&self.res[sub[max]], &self.res[sub[j]]);
                    if m.op < s.op || m.op == s.op && m.rune.len() < s.rune.len() {
                        max = j;
                    }
                }
                sub.swap(start, max);
                for j in start + 1..i {
                    self.merge_char_class(sub[start], sub[j]);
                    self.reuse(sub[j]);
                }
                self.clean_alt(sub[start]);
                out.push(sub[start]);
            }
            // ... and then emit sub[i].
            if i < sub.len() {
                out.push(sub[i]);
            }
            start = i + 1;
        }
        sub = out;

        // Round 4: Collapse runs of empty matches into a single empty
        // match.
        let mut out = Vec::new();
        for i in 0..sub.len() {
            if i + 1 < sub.len()
                && self.op_of(sub[i]) == Op::EmptyMatch
                && self.op_of(sub[i + 1]) == Op::EmptyMatch
            {
                continue;
            }
            out.push(sub[i]);
        }
        Ok(out)
    }

    /// The leading literal string that `id` begins with and its case
    /// folding.
    fn leading_string(&self, mut id: Id) -> (Vec<i32>, Flags) {
        if self.op_of(id) == Op::Concat && !self.res[id].sub.is_empty() {
            id = self.res[id].sub[0];
        }
        let re = &self.res[id];
        if re.op != Op::Literal {
            return (Vec::new(), 0);
        }
        (re.rune.clone(), re.flags & FOLD_CASE)
    }

    /// Removes the first `n` leading runes from the beginning of `id` and
    /// returns its replacement.
    fn remove_leading_string(&mut self, id: Id, n: usize) -> Id {
        grow(|| {
            if self.op_of(id) == Op::Concat && !self.res[id].sub.is_empty() {
                // Removing a leading string in a concatenation might
                // simplify the concatenation.
                let sub = self.remove_leading_string(self.res[id].sub[0], n);
                self.res[id].sub[0] = sub;
                if self.op_of(sub) == Op::EmptyMatch {
                    self.reuse(sub);
                    match self.res[id].sub.len() {
                        0 | 1 => {
                            // Impossible but handle.
                            self.res[id].op = Op::EmptyMatch;
                            self.res[id].sub.clear();
                        }
                        2 => {
                            let re = self.res[id].sub[1];
                            self.reuse(id);
                            return re;
                        }
                        _ => {
                            self.res[id].sub.remove(0);
                        }
                    }
                }
                return id;
            }
            let re = &mut self.res[id];
            if re.op == Op::Literal {
                re.rune.drain(..n);
                if re.rune.is_empty() {
                    re.op = Op::EmptyMatch;
                }
            }
            id
        })
    }

    /// The leading regexp that `id` begins with.
    fn leading_regexp(&self, id: Id) -> Option<Id> {
        let re = &self.res[id];
        if re.op == Op::EmptyMatch {
            return None;
        }
        if re.op == Op::Concat && !re.sub.is_empty() {
            let sub = re.sub[0];
            if self.op_of(sub) == Op::EmptyMatch {
                return None;
            }
            return Some(sub);
        }
        Some(id)
    }

    /// Removes the leading regexp in `id` and returns the replacement for
    /// `id`.  If `reuse`, the removed regexp goes on the free list.
    fn remove_leading_regexp(&mut self, id: Id, reuse: bool) -> Id {
        if self.op_of(id) == Op::Concat && !self.res[id].sub.is_empty() {
            if reuse {
                self.reuse(self.res[id].sub[0]);
            }
            self.res[id].sub.remove(0);
            match self.res[id].sub.len() {
                0 => {
                    self.res[id].op = Op::EmptyMatch;
                    self.res[id].sub.clear();
                }
                1 => {
                    let re = self.res[id].sub[0];
                    self.reuse(id);
                    return re;
                }
                _ => {}
            }
            return id;
        }
        if reuse {
            self.reuse(id);
        }
        self.new_regexp(Op::EmptyMatch)
    }

    // Parsing.

    fn parse(&mut self, s: &str) -> R<Id> {
        let mut t = s;
        // The rest of the pattern from the last repetition operator, if
        // the last item was one.
        let mut last_repeat = None;
        while !t.is_empty() {
            let mut repeat = None;
            'big: {
                match t.as_bytes()[0] {
                    b'(' => {
                        if self.flags & PERL_X != 0 && t.as_bytes().get(1) == Some(&b'?') {
                            // Flag changes and non-capturing groups.
                            t = self.parse_perl_flags(t)?;
                            break 'big;
                        }
                        self.num_cap += 1;
                        let id = self.op(Op::LeftParen)?;
                        self.res[id].cap = self.num_cap;
                        self.names.push(String::new());
                        t = &t[1..];
                    }
                    b'|' => {
                        self.parse_vertical_bar()?;
                        t = &t[1..];
                    }
                    b')' => {
                        self.parse_right_paren()?;
                        t = &t[1..];
                    }
                    b'^' => {
                        if self.flags & ONE_LINE != 0 {
                            self.op(Op::BeginText)?;
                        } else {
                            self.op(Op::BeginLine)?;
                        }
                        t = &t[1..];
                    }
                    b'$' => {
                        if self.flags & ONE_LINE != 0 {
                            let id = self.op(Op::EndText)?;
                            self.res[id].flags |= WAS_DOLLAR;
                        } else {
                            self.op(Op::EndLine)?;
                        }
                        t = &t[1..];
                    }
                    b'.' => {
                        if self.flags & DOT_NL != 0 {
                            self.op(Op::AnyChar)?;
                        } else {
                            self.op(Op::AnyCharNotNL)?;
                        }
                        t = &t[1..];
                    }
                    b'[' => t = self.parse_class(t)?,
                    c @ (b'*' | b'+' | b'?') => {
                        let op = match c {
                            b'*' => Op::Star,
                            b'+' => Op::Plus,
                            _ => Op::Quest,
                        };
                        let before = t;
                        t = self.repeat(op, (0, 0), before, &t[1..], last_repeat)?;
                        repeat = Some(before);
                    }
                    b'{' => match parse_repeat(t) {
                        None => {
                            // If the repeat cannot be parsed, { is a
                            // literal.
                            self.literal('{' as i32)?;
                            t = &t[1..];
                        }
                        Some((min, max, after)) => {
                            let before = t;
                            if !(0..=1000).contains(&min) || max > 1000 || max >= 0 && min > max {
                                // Numbers were too big, or max is present
                                // and min > max.
                                let expr = &before[..before.len() - after.len()];
                                return Err(SyntaxError::new(ErrorCode::InvalidRepeatSize, expr));
                            }
                            t = self.repeat(Op::Repeat, (min, max), before, after, last_repeat)?;
                            repeat = Some(before);
                        }
                    },
                    b'\\' => {
                        if self.flags & PERL_X != 0 && t.len() >= 2 {
                            match t.as_bytes()[1] {
                                b'A' => {
                                    self.op(Op::BeginText)?;
                                    t = &t[2..];
                                    break 'big;
                                }
                                b'b' => {
                                    self.op(Op::WordBoundary)?;
                                    t = &t[2..];
                                    break 'big;
                                }
                                b'B' => {
                                    self.op(Op::NoWordBoundary)?;
                                    t = &t[2..];
                                    break 'big;
                                }
                                // Any byte; not supported.
                                b'C' => {
                                    return Err(SyntaxError::new(
                                        ErrorCode::InvalidEscape,
                                        &t[..2],
                                    ));
                                }
                                b'Q' => {
                                    // \Q ... \E: the ... is always literals.
                                    let rest = &t[2..];
                                    let (lit, after) = match rest.find("\\E") {
                                        Some(i) => (&rest[..i], &rest[i + 2..]),
                                        None => (rest, ""),
                                    };
                                    t = after;
                                    for c in lit.chars() {
                                        self.literal(c as i32)?;
                                    }
                                    break 'big;
                                }
                                b'z' => {
                                    self.op(Op::EndText)?;
                                    t = &t[2..];
                                    break 'big;
                                }
                                _ => {}
                            }
                        }
                        let id = self.new_regexp(Op::CharClass);
                        self.res[id].flags = self.flags;
                        // Look for a Unicode character group like \p{Han}.
                        let mut r = Vec::new();
                        if t.len() >= 2
                            && matches!(t.as_bytes()[1], b'p' | b'P')
                            && let Some(rest) = self.parse_unicode_class(t, &mut r)?
                        {
                            self.res[id].rune = r;
                            t = rest;
                            self.push(id)?;
                            break 'big;
                        }
                        // Perl character class escape.
                        if let Some(rest) = self.parse_perl_class_escape(t, &mut r) {
                            self.res[id].rune = r;
                            t = rest;
                            self.push(id)?;
                            break 'big;
                        }
                        self.reuse(id);
                        // Ordinary single-character escape.
                        let (c, rest) = parse_escape(t)?;
                        t = rest;
                        self.literal(c)?;
                    }
                    _ => {
                        let (c, rest) = next_rune(t);
                        self.literal(c)?;
                        t = rest;
                    }
                }
            }
            last_repeat = repeat;
        }
        self.concat()?;
        if self.swap_vertical_bar() {
            // Pop the vertical bar.
            self.stack.pop();
        }
        self.alternate()?;
        if self.stack.len() != 1 {
            return Err(whole(ErrorCode::MissingParen));
        }
        Ok(self.stack[0])
    }

    /// Parses a Perl flag setting or non-capturing group or both, like
    /// `(?i)` or `(?:` or `(?i:`, at the start of `s`, which begins with
    /// `(?`, and returns the rest of `s`.
    fn parse_perl_flags<'a>(&mut self, s: &'a str) -> R<&'a str> {
        let b = s.as_bytes();
        // Named captures: (?P<name>expr) and (?<name>expr).
        let starts_with_p = b.len() > 4 && b[2] == b'P' && b[3] == b'<';
        let starts_with_name = b.len() > 3 && b[2] == b'<';
        if starts_with_p || starts_with_name {
            let expr_start = if starts_with_name { 3 } else { 4 };
            let Some(end) = s.find('>') else {
                return Err(SyntaxError::new(ErrorCode::InvalidNamedCapture, s));
            };
            let capture = &s[..end + 1];
            let name = &s[expr_start..end];
            if !is_valid_capture_name(name) {
                return Err(SyntaxError::new(ErrorCode::InvalidNamedCapture, capture));
            }
            // Like an ordinary capture, but named.
            self.num_cap += 1;
            let id = self.op(Op::LeftParen)?;
            self.res[id].cap = self.num_cap;
            self.res[id].name = name.to_string();
            self.names.push(name.to_string());
            return Ok(&s[end + 1..]);
        }
        // A non-capturing group.  Might also twiddle Perl flags.
        let mut t = &s[2..];
        let mut flags = self.flags;
        let mut sign = 1;
        let mut saw_flag = false;
        while !t.is_empty() {
            let (c, rest) = next_rune(t);
            t = rest;
            match char::from_u32(c as u32).unwrap_or('\u{FFFD}') {
                'i' => {
                    flags |= FOLD_CASE;
                    saw_flag = true;
                }
                'm' => {
                    flags &= !ONE_LINE;
                    saw_flag = true;
                }
                's' => {
                    flags |= DOT_NL;
                    saw_flag = true;
                }
                'U' => {
                    flags |= NON_GREEDY;
                    saw_flag = true;
                }
                // Switch to negation.
                '-' => {
                    if sign < 0 {
                        break;
                    }
                    sign = -1;
                    // Invert flags so that | above turn into &^ and vice
                    // versa.  They're inverted again below.
                    flags = !flags;
                    saw_flag = false;
                }
                // End of flags, starting a group or not.
                c @ (':' | ')') => {
                    if sign < 0 {
                        if !saw_flag {
                            break;
                        }
                        flags = !flags;
                    }
                    if c == ':' {
                        // Open a new group.
                        self.op(Op::LeftParen)?;
                    }
                    self.flags = flags;
                    return Ok(t);
                }
                _ => break,
            }
        }
        Err(SyntaxError::new(
            ErrorCode::InvalidPerlOp,
            &s[..s.len() - t.len()],
        ))
    }

    fn is_char_class(&self, id: Id) -> bool {
        let re = &self.res[id];
        re.op == Op::Literal && re.rune.len() == 1
            || matches!(re.op, Op::CharClass | Op::AnyCharNotNL | Op::AnyChar)
    }

    fn match_rune(&self, id: Id, r: i32) -> bool {
        let re = &self.res[id];
        match re.op {
            Op::Literal => re.rune.len() == 1 && re.rune[0] == r,
            Op::CharClass => re.rune.chunks(2).any(|p| p[0] <= r && r <= p[1]),
            Op::AnyCharNotNL => r != '\n' as i32,
            Op::AnyChar => true,
            _ => false,
        }
    }

    /// Handles a | in the input.
    fn parse_vertical_bar(&mut self) -> R<()> {
        self.concat()?;
        // The concatenation just parsed is on top of the stack.  If it
        // sits above an opVerticalBar, swap it below (things below an
        // opVerticalBar become an alternation).  Otherwise, push a new
        // vertical bar.
        if !self.swap_vertical_bar() {
            self.op(Op::VerticalBar)?;
        }
        Ok(())
    }

    /// Makes `dst` = `dst`|`src`.  `dst`'s op must be at least `src`'s.
    fn merge_char_class(&mut self, dst: Id, src: Id) {
        let (sop, sflags, srune) = {
            let s = &self.res[src];
            (s.op, s.flags, s.rune.clone())
        };
        let src_nl = self.match_rune(src, '\n' as i32);
        let d = &mut self.res[dst];
        match d.op {
            // src doesn't add anything.
            Op::AnyChar => {}
            // src might add \n.
            Op::AnyCharNotNL => {
                if src_nl {
                    d.op = Op::AnyChar;
                }
            }
            // src is simpler, so either a literal or a char class.
            Op::CharClass => {
                if sop == Op::Literal {
                    append_literal(&mut d.rune, srune[0], sflags);
                } else {
                    append_class(&mut d.rune, &srune);
                }
            }
            // Both literals.
            Op::Literal => {
                if srune[0] == d.rune[0] && sflags == d.flags {
                    return;
                }
                d.op = Op::CharClass;
                let d0 = d.rune[0];
                d.rune.clear();
                append_literal(&mut d.rune, d0, d.flags);
                append_literal(&mut d.rune, srune[0], sflags);
            }
            _ => {}
        }
    }

    /// If the top of the stack is an element followed by an opVerticalBar,
    /// swaps the two and returns true.
    fn swap_vertical_bar(&mut self) -> bool {
        let n = self.stack.len();
        // If above and below the vertical bar are literals or char
        // classes, they merge into a single char class.
        if n >= 3
            && self.op_of(self.stack[n - 2]) == Op::VerticalBar
            && self.is_char_class(self.stack[n - 1])
            && self.is_char_class(self.stack[n - 3])
        {
            let mut re1 = self.stack[n - 1];
            let mut re3 = self.stack[n - 3];
            // Make re3 the more complex of the two.
            if self.op_of(re1) > self.op_of(re3) {
                std::mem::swap(&mut re1, &mut re3);
                self.stack[n - 3] = re3;
            }
            self.merge_char_class(re3, re1);
            self.reuse(re1);
            self.stack.pop();
            return true;
        }
        if n >= 2 {
            let re1 = self.stack[n - 1];
            let re2 = self.stack[n - 2];
            if self.op_of(re2) == Op::VerticalBar {
                if n >= 3 {
                    // Now out of reach.  Clean opportunistically.
                    self.clean_alt(self.stack[n - 3]);
                }
                self.stack[n - 2] = re1;
                self.stack[n - 1] = re2;
                return true;
            }
        }
        false
    }

    /// Handles a ) in the input.
    fn parse_right_paren(&mut self) -> R<()> {
        self.concat()?;
        if self.swap_vertical_bar() {
            // Pop the vertical bar.
            self.stack.pop();
        }
        self.alternate()?;
        let n = self.stack.len();
        if n < 2 {
            return Err(whole(ErrorCode::UnexpectedParen));
        }
        let re1 = self.stack[n - 1];
        let re2 = self.stack[n - 2];
        self.stack.truncate(n - 2);
        if self.op_of(re2) != Op::LeftParen {
            return Err(whole(ErrorCode::UnexpectedParen));
        }
        // Restore the flags at the time of the paren.
        self.flags = self.res[re2].flags;
        if self.res[re2].cap == 0 {
            // Just for grouping.
            self.push(re1)?;
        } else {
            self.res[re2].op = Op::Capture;
            self.res[re2].sub = vec![re1];
            self.push(re2)?;
        }
        Ok(())
    }

    /// Parses a leading Perl character class escape like \d from the
    /// beginning of `s`, appending its characters to `r`, and returns the
    /// rest of `s`.
    fn parse_perl_class_escape<'a>(&self, s: &'a str, r: &mut Vec<i32>) -> Option<&'a str> {
        if self.flags & PERL_X == 0 || s.len() < 2 || !s.starts_with('\\') {
            return None;
        }
        let (sign, class) = perl_group(s.get(0..2)?)?;
        self.append_group(r, sign, class);
        Some(&s[2..])
    }

    /// Parses a leading POSIX named character class like [:alnum:] from
    /// the beginning of `s`, appending its characters to `r`, and returns
    /// the rest of `s`.
    fn parse_named_class<'a>(&self, s: &'a str, r: &mut Vec<i32>) -> R<Option<&'a str>> {
        if !s.starts_with("[:") {
            return Ok(None);
        }
        let Some(i) = s[2..].find(":]") else {
            return Ok(None);
        };
        let i = i + 2;
        let (name, rest) = (&s[..i + 2], &s[i + 2..]);
        let Some((sign, class)) = posix_group(name) else {
            return Err(SyntaxError::new(ErrorCode::InvalidCharRange, name));
        };
        self.append_group(r, sign, class);
        Ok(Some(rest))
    }

    fn append_group(&self, r: &mut Vec<i32>, sign: i32, class: &[i32]) {
        if self.flags & FOLD_CASE == 0 {
            if sign < 0 {
                append_negated_class(r, class);
            } else {
                append_class(r, class);
            }
        } else {
            let mut tmp = Vec::new();
            append_folded_class(&mut tmp, class);
            clean_class(&mut tmp);
            if sign < 0 {
                append_negated_class(r, &tmp);
            } else {
                append_class(r, &tmp);
            }
        }
    }

    /// Parses a leading Unicode character class like \p{Han} from the
    /// beginning of `s`, appending its characters to `r`, and returns the
    /// rest of `s`.
    fn parse_unicode_class<'a>(&mut self, s: &'a str, r: &mut Vec<i32>) -> R<Option<&'a str>> {
        let b = s.as_bytes();
        if self.flags & UNICODE_GROUPS == 0
            || b.len() < 2
            || b[0] != b'\\'
            || b[1] != b'p' && b[1] != b'P'
        {
            return Ok(None);
        }
        let mut sign = if b[1] == b'P' { -1 } else { 1 };
        let (c, t) = next_rune(&s[2..]);
        let (seq, mut name, rest) = if c != '{' as i32 {
            // Single-letter name.
            let seq = &s[..s.len() - t.len()];
            (seq, &seq[2..], t)
        } else {
            // Name is in braces.
            let Some(end) = s.find('}') else {
                return Err(SyntaxError::new(ErrorCode::InvalidCharRange, s));
            };
            (&s[..end + 1], &s[3..end], &s[end + 1..])
        };
        // Group can have leading negation too.
        if let Some(n) = name.strip_prefix('^') {
            sign = -sign;
            name = n;
        }
        let name = canonical_name(name);
        let Some((table, fold, negate)) = unicode::unicode_class(&name) else {
            return Err(SyntaxError::new(ErrorCode::InvalidCharRange, seq));
        };
        if negate {
            sign = -sign;
        }
        let fold = self.flags & FOLD_CASE != 0 && fold;
        let tab = self
            .unicode_tables
            .entry((name, fold))
            .or_insert_with(|| {
                let tab: Vec<i32> = unicode::table_ranges(table)
                    .into_iter()
                    .flat_map(|(lo, hi)| [lo as i32, hi as i32])
                    .collect();
                if fold {
                    case_fold_closure(&tab).into()
                } else {
                    tab.into()
                }
            })
            .clone();
        if sign > 0 {
            append_class(r, &tab);
        } else {
            append_negated_class(r, &tab);
        }
        Ok(Some(rest))
    }

    /// Parses a character class at the beginning of `s` and pushes it.
    fn parse_class<'a>(&mut self, s: &'a str) -> R<&'a str> {
        let mut t = &s[1..]; // chop [
        let id = self.new_regexp(Op::CharClass);
        self.res[id].flags = self.flags;
        let mut class: Vec<i32> = Vec::new();
        let mut sign = 1;
        if let Some(rest) = t.strip_prefix('^') {
            sign = -1;
            t = rest;
            // If the character class doesn't match \n, add it here, so
            // that negation will remove it.
            if self.flags & CLASS_NL == 0 {
                class.extend(['\n' as i32, '\n' as i32]);
            }
        }
        // ] and - are okay as the first character in a class.
        let mut first = true;
        while t.is_empty() || !t.starts_with(']') || first {
            // POSIX: - is only okay unescaped as the first or last in a
            // class.  Perl: - is okay anywhere.
            if t.starts_with('-')
                && self.flags & PERL_X == 0
                && !first
                && (t.len() == 1 || t.as_bytes()[1] != b']')
            {
                let (_, rest) = next_rune(&t[1..]);
                let expr = &t[..t.len() - rest.len()];
                return Err(SyntaxError::new(ErrorCode::InvalidCharRange, expr));
            }
            first = false;
            // Look for POSIX [:alnum:] etc.
            if t.len() > 2
                && t.starts_with("[:")
                && let Some(nt) = self.parse_named_class(t, &mut class)?
            {
                t = nt;
                continue;
            }
            // Look for a Unicode character group like \p{Han}.
            if let Some(nt) = self.parse_unicode_class(t, &mut class)? {
                t = nt;
                continue;
            }
            // Look for a Perl character class symbol (an extension).
            if let Some(nt) = self.parse_perl_class_escape(t, &mut class) {
                t = nt;
                continue;
            }
            // A single character or a range.
            let rng = t;
            let (lo, nt) = parse_class_char(t, s)?;
            t = nt;
            let mut hi = lo;
            if t.len() >= 2 && t.as_bytes()[0] == b'-' && t.as_bytes()[1] != b']' {
                t = &t[1..];
                let (h, nt) = parse_class_char(t, s)?;
                hi = h;
                t = nt;
                if hi < lo {
                    let expr = &rng[..rng.len() - t.len()];
                    return Err(SyntaxError::new(ErrorCode::InvalidCharRange, expr));
                }
            }
            if self.flags & FOLD_CASE == 0 {
                append_range(&mut class, lo, hi);
            } else {
                append_folded_range(&mut class, lo, hi);
            }
        }
        t = &t[1..]; // chop ]
        clean_class(&mut class);
        if sign < 0 {
            negate_class(&mut class);
        }
        self.res[id].rune = class;
        self.push(id)?;
        Ok(t)
    }

    // Simplify.

    /// Go's `Regexp.Simplify`.
    fn simplify(&mut self, id: Id) -> Id {
        grow(|| {
            let re = self.res[id].clone();
            match re.op {
                Op::Capture | Op::Concat | Op::Alternate => {
                    let mut new_subs: Option<Vec<Id>> = None;
                    for (i, &sub) in re.sub.iter().enumerate() {
                        let nsub = self.simplify(sub);
                        if new_subs.is_none() && nsub != sub {
                            new_subs = Some(re.sub[..i].to_vec());
                        }
                        if let Some(subs) = &mut new_subs {
                            subs.push(nsub);
                        }
                    }
                    match new_subs {
                        None => id,
                        Some(subs) => {
                            let mut nre = re;
                            nre.rune.clear();
                            nre.sub = subs;
                            self.alloc(nre)
                        }
                    }
                }
                Op::Star | Op::Plus | Op::Quest => {
                    let sub = self.simplify(re.sub[0]);
                    self.simplify1(re.op, re.flags, sub, Some(id))
                }
                Op::Repeat => {
                    // Special case: x{0} matches the empty string and
                    // doesn't even need to consider x.
                    if re.min == 0 && re.max == 0 {
                        return self.alloc(Re::new(Op::EmptyMatch));
                    }
                    // The fun begins.
                    let sub = self.simplify(re.sub[0]);
                    // x{n,} means at least n matches of x.
                    if re.max == -1 {
                        // Special case: x{0,} is x*.
                        if re.min == 0 {
                            return self.simplify1(Op::Star, re.flags, sub, None);
                        }
                        // Special case: x{1,} is x+.
                        if re.min == 1 {
                            return self.simplify1(Op::Plus, re.flags, sub, None);
                        }
                        // General case: x{4,} is xxxx+.
                        let mut subs = vec![sub; (re.min - 1) as usize];
                        subs.push(self.simplify1(Op::Plus, re.flags, sub, None));
                        let mut nre = Re::new(Op::Concat);
                        nre.sub = subs;
                        return self.alloc(nre);
                    }
                    // Special case: x{1} is just x.
                    if re.min == 1 && re.max == 1 {
                        return sub;
                    }
                    // General case: x{n,m} means n copies of x and m copies
                    // of x?.  The machine will do less work if we nest the
                    // final m copies, so that x{2,5} = xx(x(x(x)?)?)?
                    let mut prefix: Option<Re> = None;
                    if re.min > 0 {
                        let mut p = Re::new(Op::Concat);
                        p.sub = vec![sub; re.min as usize];
                        prefix = Some(p);
                    }
                    // Build and attach the suffix: (x(x(x)?)?)?
                    if re.max > re.min {
                        let mut suffix = self.simplify1(Op::Quest, re.flags, sub, None);
                        for _ in re.min + 1..re.max {
                            let mut nre2 = Re::new(Op::Concat);
                            nre2.sub = vec![sub, suffix];
                            let nre2 = self.alloc(nre2);
                            suffix = self.simplify1(Op::Quest, re.flags, nre2, None);
                        }
                        match &mut prefix {
                            None => return suffix,
                            Some(p) => p.sub.push(suffix),
                        }
                    }
                    if let Some(p) = prefix {
                        return self.alloc(p);
                    }
                    // Some degenerate case like min > max or min < max < 0.
                    // Handle as impossible match.
                    self.alloc(Re::new(Op::NoMatch))
                }
                _ => id,
            }
        })
    }

    /// Go's `simplify1`: the simple form of `op` applied to `sub`, which is
    /// `re` if `re` is that already.
    fn simplify1(&mut self, op: Op, flags: Flags, sub: Id, re: Option<Id>) -> Id {
        let s = &self.res[sub];
        // Special case: repeat the empty string as much as you want, but
        // it's still the empty string.
        if s.op == Op::EmptyMatch {
            return sub;
        }
        // The operators are idempotent if the flags match.
        if op == s.op && flags & NON_GREEDY == s.flags & NON_GREEDY {
            return sub;
        }
        if let Some(re) = re {
            let r = &self.res[re];
            if r.op == op && r.flags & NON_GREEDY == flags & NON_GREEDY && sub == r.sub[0] {
                return re;
            }
        }
        let mut nre = Re::new(op);
        nre.flags = flags;
        nre.sub = vec![sub];
        self.alloc(nre)
    }

    /// A new node outside the parser's accounting (Go's `new(Regexp)`).
    fn alloc(&mut self, re: Re) -> Id {
        self.res.push(re);
        self.res.len() - 1
    }

    /// Go's `Regexp.Equal` for possibly nil regexps.
    fn dump(&self, id: Id, out: &mut String) {
        use std::fmt::Write;
        grow(|| {
            let re = &self.res[id];
            let _ = write!(out, "{}/{:x}", re.op as u8, re.flags);
            match re.op {
                Op::Literal | Op::CharClass => {
                    let runes: Vec<String> = re.rune.iter().map(|r| r.to_string()).collect();
                    let _ = write!(out, "[{}]", runes.join(" "));
                }
                Op::Repeat => {
                    let _ = write!(out, "{{{},{}}}", re.min, re.max);
                }
                Op::Capture => {
                    let _ = write!(out, "<{},{}>", re.cap, re.name);
                }
                _ => {}
            }
            if !re.sub.is_empty() {
                out.push('(');
                for (i, &sub) in re.sub.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    self.dump(sub, out);
                }
                out.push(')');
            }
        })
    }

    fn equal(&self, x: Option<Id>, y: Option<Id>) -> bool {
        match (x, y) {
            (None, None) => true,
            (Some(x), Some(y)) => self.equal_re(x, y),
            _ => false,
        }
    }

    fn equal_re(&self, x: Id, y: Id) -> bool {
        grow(|| {
            let (a, b) = (&self.res[x], &self.res[y]);
            if a.op != b.op {
                return false;
            }
            match a.op {
                // The parse flags remember whether this is \z or \Z.
                Op::EndText => a.flags & WAS_DOLLAR == b.flags & WAS_DOLLAR,
                // Go 1.27's Equal compares FoldCase too.
                Op::Literal | Op::CharClass => {
                    a.flags & FOLD_CASE == b.flags & FOLD_CASE && a.rune == b.rune
                }
                Op::Alternate | Op::Concat => {
                    a.sub.len() == b.sub.len()
                        && a.sub.iter().zip(&b.sub).all(|(&x, &y)| self.equal_re(x, y))
                }
                Op::Star | Op::Plus | Op::Quest => {
                    a.flags & NON_GREEDY == b.flags & NON_GREEDY
                        && self.equal_re(a.sub[0], b.sub[0])
                }
                Op::Repeat => {
                    a.flags & NON_GREEDY == b.flags & NON_GREEDY
                        && a.min == b.min
                        && a.max == b.max
                        && self.equal_re(a.sub[0], b.sub[0])
                }
                Op::Capture => {
                    a.cap == b.cap && a.name == b.name && self.equal_re(a.sub[0], b.sub[0])
                }
                _ => true,
            }
        })
    }

    /// The top of the tree at `id` as a [`Node`]: a concatenation's subs
    /// at the top and a star's operand below them.
    fn node(&self, id: Id, depth: usize) -> Node {
        let re = &self.res[id];
        match re.op {
            Op::BeginText => Node::BeginText,
            Op::EndText => Node::EndText,
            Op::AnyChar => Node::AnyChar { nl: true },
            Op::AnyCharNotNL => Node::AnyChar { nl: false },
            Op::Literal => Node::Literal {
                runes: re.rune.clone(),
                fold: re.flags & FOLD_CASE != 0,
            },
            Op::EmptyMatch => Node::Empty,
            Op::Star if depth < 2 => Node::Star(
                Box::new(self.node(re.sub[0], depth + 1)),
                re.flags & NON_GREEDY != 0,
            ),
            Op::Concat if depth == 0 => {
                Node::Concat(re.sub.iter().map(|&s| self.node(s, 1)).collect())
            }
            _ => Node::Other,
        }
    }

    /// The tree at `id` as the `regex-syntax` crate's IR, matching as Go's
    /// compiled program does.
    fn hir(&self, id: Id) -> Hir {
        grow(|| {
            let re = &self.res[id];
            let repeat = |min: i32, max: i32| {
                Hir::repetition(hir::Repetition {
                    min: min as u32,
                    max: u32::try_from(max).ok(),
                    greedy: re.flags & NON_GREEDY == 0,
                    sub: Box::new(self.hir(re.sub[0])),
                })
            };
            match re.op {
                Op::NoMatch => Hir::fail(),
                Op::EmptyMatch => Hir::empty(),
                Op::Literal => literal_hir(&re.rune, re.flags & FOLD_CASE != 0),
                Op::CharClass => class_hir(&re.rune),
                Op::AnyCharNotNL => Hir::dot(hir::Dot::AnyCharExceptLF),
                Op::AnyChar => Hir::dot(hir::Dot::AnyChar),
                Op::BeginLine => Hir::look(Look::StartLF),
                Op::EndLine => Hir::look(Look::EndLF),
                Op::BeginText => Hir::look(Look::Start),
                Op::EndText => Hir::look(Look::End),
                // Go's \b is ASCII.
                Op::WordBoundary => Hir::look(Look::WordAscii),
                Op::NoWordBoundary => Hir::look(Look::WordAsciiNegate),
                Op::Capture => Hir::capture(hir::Capture {
                    index: re.cap as u32,
                    name: None,
                    sub: Box::new(self.hir(re.sub[0])),
                }),
                Op::Star => repeat(0, -1),
                Op::Plus => repeat(1, -1),
                Op::Quest => repeat(0, 1),
                Op::Repeat => repeat(re.min, re.max),
                Op::Concat => Hir::concat(re.sub.iter().map(|&sub| self.hir(sub)).collect()),
                Op::Alternate => {
                    Hir::alternation(re.sub.iter().map(|&sub| self.hir(sub)).collect())
                }
                Op::LeftParen | Op::VerticalBar => unreachable!("pseudo-op in a parsed tree"),
            }
        })
    }
}

/// The IR of a literal string of `runes`, each matching its case-fold
/// orbit if `fold` (as Go's `InstRune` with the `FoldCase` flag does).
/// A surrogate, which Go's parser accepts, matches nothing in valid UTF-8.
fn literal_hir(runes: &[i32], fold: bool) -> Hir {
    let mut out = Vec::new();
    let mut lit = String::new();
    for &r in runes {
        let Some(c) = u32::try_from(r).ok().and_then(char::from_u32) else {
            return Hir::fail();
        };
        if fold && simple_fold(r) != r {
            if !lit.is_empty() {
                out.push(Hir::literal(std::mem::take(&mut lit).into_bytes()));
            }
            let mut orbit = vec![r, r];
            orbit.extend(fold_orbit(r).flat_map(|f| [f, f]));
            clean_class(&mut orbit);
            out.push(class_hir(&orbit));
        } else {
            lit.push(c);
        }
    }
    if !lit.is_empty() {
        out.push(Hir::literal(lit.into_bytes()));
    }
    Hir::concat(out)
}

/// The IR of the clean class `r`.  Surrogates, which Go's parser accepts
/// but which can't occur in valid UTF-8, are dropped.
fn class_hir(r: &[i32]) -> Hir {
    let ranges = r
        .chunks(2)
        .flat_map(|p| [(p[0], p[1].min(0xD7FF)), (p[0].max(0xE000), p[1])])
        .filter(|(lo, hi)| lo <= hi)
        .map(|(lo, hi)| {
            let c = |r: i32| char::from_u32(r as u32).expect("not a surrogate");
            hir::ClassUnicodeRange::new(c(lo), c(hi))
        });
    Hir::class(hir::Class::Unicode(hir::ClassUnicode::new(ranges)))
}

/// Parses {min} (max=min) or {min,} (max=-1) or {min,max} at the start of
/// `s`.  If the values are too big, min is -1.
fn parse_repeat(s: &str) -> Option<(i32, i32, &str)> {
    let s = s.strip_prefix('{')?;
    let (mut min, s) = parse_int(s)?;
    let max;
    let mut s = s;
    match s.as_bytes().first()? {
        b',' => {
            s = &s[1..];
            if s.as_bytes().first()? == &b'}' {
                max = -1;
            } else {
                let (m, rest) = parse_int(s)?;
                s = rest;
                max = m;
                if max < 0 {
                    // parse_int found too big a number.
                    min = -1;
                }
            }
        }
        _ => max = min,
    }
    let rest = s.strip_prefix('}')?;
    Some((min, max, rest))
}

/// Parses a decimal integer at the start of `s`: -1 if it's too big.
fn parse_int(s: &str) -> Option<(i32, &str)> {
    let b = s.as_bytes();
    if b.is_empty() || !b[0].is_ascii_digit() {
        return None;
    }
    // Disallow leading zeros.
    if b.len() >= 2 && b[0] == b'0' && b[1].is_ascii_digit() {
        return None;
    }
    let ndigits = b.iter().take_while(|c| c.is_ascii_digit()).count();
    let mut n: i32 = 0;
    for &c in &b[..ndigits] {
        // Avoid overflow.
        if n >= 100_000_000 {
            n = -1;
            break;
        }
        n = n * 10 + (c - b'0') as i32;
    }
    Some((n, &s[ndigits..]))
}

/// Parses an escape sequence at the start of `s` and returns the rune.
fn parse_escape(s: &str) -> R<(i32, &str)> {
    let t = &s[1..];
    if t.is_empty() {
        return Err(SyntaxError::new(ErrorCode::TrailingBackslash, ""));
    }
    let (c, mut t) = next_rune(t);
    // Go's error quotes the escape up to where it went wrong.
    let invalid = |t: &str| {
        Err(SyntaxError::new(
            ErrorCode::InvalidEscape,
            &s[..s.len() - t.len()],
        ))
    };
    let Some(ch) = char::from_u32(c as u32) else {
        return invalid(t);
    };
    match ch {
        // Octal escapes.
        '0'..='7' => {
            // A single non-zero digit is a backreference; not supported.
            if ch != '0'
                && !t
                    .as_bytes()
                    .first()
                    .is_some_and(|d| (b'0'..=b'7').contains(d))
            {
                return invalid(t);
            }
            // Consume up to three octal digits; already have one.
            let mut r = c - '0' as i32;
            for _ in 1..3 {
                match t.as_bytes().first() {
                    Some(d @ b'0'..=b'7') => {
                        r = r * 8 + (d - b'0') as i32;
                        t = &t[1..];
                    }
                    _ => break,
                }
            }
            Ok((r, t))
        }
        // Hexadecimal escapes.
        'x' => {
            if t.is_empty() {
                return invalid(t);
            }
            let (c, rest) = next_rune(t);
            t = rest;
            if c == '{' as i32 {
                // Any number of hex digits in braces, at least one.
                let mut nhex = 0;
                let mut r = 0;
                loop {
                    if t.is_empty() {
                        return invalid(t);
                    }
                    let (c, rest) = next_rune(t);
                    t = rest;
                    if c == '}' as i32 {
                        break;
                    }
                    let v = unhex(c);
                    if v < 0 {
                        return invalid(t);
                    }
                    r = r * 16 + v;
                    if r > MAX_RUNE {
                        return invalid(t);
                    }
                    nhex += 1;
                }
                if nhex == 0 {
                    return invalid(t);
                }
                return Ok((r, t));
            }
            // Easy case: two hex digits.
            let x = unhex(c);
            let (c, rest) = next_rune(t);
            t = rest;
            let y = unhex(c);
            if x < 0 || y < 0 {
                return invalid(t);
            }
            Ok((x * 16 + y, t))
        }
        // C escapes.  There is no case 'b', which is Perl's word boundary.
        'a' => Ok((7, t)),
        'f' => Ok((12, t)),
        'n' => Ok((10, t)),
        'r' => Ok((13, t)),
        't' => Ok((9, t)),
        'v' => Ok((11, t)),
        // Escaped non-word characters are always themselves.
        _ if c < 0x80 && !is_alnum(c) => Ok((c, t)),
        _ => invalid(t),
    }
}

/// Parses a character class character at the start of `s`, which is in
/// the class `whole_class` (the rest of the pattern from its `[`).
fn parse_class_char<'a>(s: &'a str, whole_class: &str) -> R<(i32, &'a str)> {
    if s.is_empty() {
        return Err(SyntaxError::new(ErrorCode::MissingBracket, whole_class));
    }
    // Allow regular escape sequences even though many need not be escaped
    // in this context.
    if s.starts_with('\\') {
        return parse_escape(s);
    }
    Ok(next_rune(s))
}

/// The first rune of `s` and the rest: like Go's `utf8.DecodeRuneInString`,
/// U+FFFD for an empty string.  (A Rust string is valid UTF-8.)
fn next_rune(s: &str) -> (i32, &str) {
    match s.chars().next() {
        Some(c) => (c as i32, &s[c.len_utf8()..]),
        None => (0xFFFD, s),
    }
}

fn is_valid_capture_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c == '_' || is_alnum(c as i32))
}

fn is_alnum(c: i32) -> bool {
    u8::try_from(c).is_ok_and(|c| c.is_ascii_alphanumeric())
}

fn unhex(c: i32) -> i32 {
    match u8::try_from(c) {
        Ok(c @ b'0'..=b'9') => (c - b'0') as i32,
        Ok(c @ b'a'..=b'f') => (c - b'a' + 10) as i32,
        Ok(c @ b'A'..=b'F') => (c - b'A' + 10) as i32,
        _ => -1,
    }
}

const PERL_DIGIT: &[i32] = &[0x30, 0x39];
const PERL_SPACE: &[i32] = &[0x9, 0xa, 0xc, 0xd, 0x20, 0x20];
const PERL_WORD: &[i32] = &[0x30, 0x39, 0x41, 0x5a, 0x5f, 0x5f, 0x61, 0x7a];

/// Go's `perlGroup`.
fn perl_group(name: &str) -> Option<(i32, &'static [i32])> {
    Some(match name {
        "\\d" => (1, PERL_DIGIT),
        "\\D" => (-1, PERL_DIGIT),
        "\\s" => (1, PERL_SPACE),
        "\\S" => (-1, PERL_SPACE),
        "\\w" => (1, PERL_WORD),
        "\\W" => (-1, PERL_WORD),
        _ => return None,
    })
}

/// Go's `posixGroup`.
fn posix_group(name: &str) -> Option<(i32, &'static [i32])> {
    let (sign, name) = match name.strip_prefix("[:^") {
        Some(rest) => (-1, rest),
        None => (1, name.strip_prefix("[:")?),
    };
    let class: &[i32] = match name {
        "alnum:]" => &[0x30, 0x39, 0x41, 0x5a, 0x61, 0x7a],
        "alpha:]" => &[0x41, 0x5a, 0x61, 0x7a],
        "ascii:]" => &[0x0, 0x7f],
        "blank:]" => &[0x9, 0x9, 0x20, 0x20],
        "cntrl:]" => &[0x0, 0x1f, 0x7f, 0x7f],
        "digit:]" => &[0x30, 0x39],
        "graph:]" => &[0x21, 0x7e],
        "lower:]" => &[0x61, 0x7a],
        "print:]" => &[0x20, 0x7e],
        "punct:]" => &[0x21, 0x2f, 0x3a, 0x40, 0x5b, 0x60, 0x7b, 0x7e],
        "space:]" => &[0x9, 0xd, 0x20, 0x20],
        "upper:]" => &[0x41, 0x5a],
        "word:]" => PERL_WORD,
        "xdigit:]" => &[0x30, 0x39, 0x41, 0x46, 0x61, 0x66],
        _ => return None,
    };
    Some((sign, class))
}

/// Go's `canonicalName`: the name with its first letter in upper case,
/// the rest in lower case, and no '_', '-' or ' '.
fn canonical_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut first = true;
    for c in name.bytes() {
        match c {
            b'_' | b'-' | b' ' => {}
            c if first => {
                out.push(c.to_ascii_uppercase() as char);
                first = false;
            }
            c => out.push(c.to_ascii_lowercase() as char),
        }
    }
    out
}

/// Go's `unicode.SimpleFold`: the next rune in `r`'s orbit, wrapping.
fn simple_fold(r: i32) -> i32 {
    match u32::try_from(r) {
        Ok(u) => unicode::simple_fold(u) as i32,
        Err(_) => r,
    }
}

/// The other runes in `r`'s case-fold orbit, in `SimpleFold` order.
fn fold_orbit(r: i32) -> impl Iterator<Item = i32> {
    std::iter::successors(Some(simple_fold(r)), move |&f| Some(simple_fold(f)))
        .take_while(move |&f| f != r)
}

/// Go's `minFoldRune`: the minimum rune fold-equivalent to `r`.
fn min_fold_rune(r: i32) -> i32 {
    if !(MIN_FOLD..=MAX_FOLD).contains(&r) {
        return r;
    }
    fold_orbit(r).fold(r, i32::min)
}

/// `class` and the case-fold orbits of its runes (Go's table and fold
/// table merged), cleaned.
fn case_fold_closure(class: &[i32]) -> Vec<i32> {
    let mut out = class.to_vec();
    for p in class.chunks(2) {
        unicode::for_each_folding(p[0] as u32, p[1] as u32, |c| {
            out.extend(fold_orbit(c as i32).flat_map(|f| [f, f]));
        });
    }
    clean_class(&mut out);
    out
}

/// Sorts and merges the ranges in `r`.
fn clean_class(r: &mut Vec<i32>) {
    let mut pairs: Vec<(i32, i32)> = r.chunks(2).map(|p| (p[0], p[1])).collect();
    // Sort by lo increasing, hi decreasing to break ties.
    pairs.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    r.clear();
    for (lo, hi) in pairs {
        if let Some(last) = r.last_mut()
            && lo <= *last + 1
        {
            if hi > *last {
                *last = hi;
            }
            continue;
        }
        r.extend([lo, hi]);
    }
}

fn append_literal(r: &mut Vec<i32>, x: i32, flags: Flags) {
    if flags & FOLD_CASE != 0 {
        append_folded_range(r, x, x);
    } else {
        append_range(r, x, x);
    }
}

/// Appends the range lo-hi to `r`, merging it with one of the last two
/// ranges if they touch.
fn append_range(r: &mut Vec<i32>, lo: i32, hi: i32) {
    let n = r.len();
    for i in [2, 4] {
        if n >= i {
            let (rlo, rhi) = (r[n - i], r[n - i + 1]);
            if lo <= rhi + 1 && rlo <= hi + 1 {
                if lo < rlo {
                    r[n - i] = lo;
                }
                if hi > rhi {
                    r[n - i + 1] = hi;
                }
                return;
            }
        }
    }
    r.extend([lo, hi]);
}

/// Appends the range lo-hi and its case folding to `r`.
fn append_folded_range(r: &mut Vec<i32>, mut lo: i32, mut hi: i32) {
    // Optimizations.
    if lo <= MIN_FOLD && hi >= MAX_FOLD || hi < MIN_FOLD || lo > MAX_FOLD {
        // Range is full (or empty) of folding.
        append_range(r, lo, hi);
        return;
    }
    if lo < MIN_FOLD {
        // [lo, MIN_FOLD-1] needs no folding.
        append_range(r, lo, MIN_FOLD - 1);
        lo = MIN_FOLD;
    }
    if hi > MAX_FOLD {
        // [MAX_FOLD+1, hi] needs no folding.
        append_range(r, MAX_FOLD + 1, hi);
        hi = MAX_FOLD;
    }
    // Brute force.  Depend on append_range to coalesce ranges on the fly.
    for c in lo..=hi {
        append_range(r, c, c);
        for f in fold_orbit(c) {
            append_range(r, f, f);
        }
    }
}

fn append_class(r: &mut Vec<i32>, x: &[i32]) {
    for p in x.chunks(2) {
        append_range(r, p[0], p[1]);
    }
}

fn append_folded_class(r: &mut Vec<i32>, x: &[i32]) {
    for p in x.chunks(2) {
        append_folded_range(r, p[0], p[1]);
    }
}

/// Appends the negation of the sorted class `x` to `r`.
fn append_negated_class(r: &mut Vec<i32>, x: &[i32]) {
    let mut next_lo = 0;
    for p in x.chunks(2) {
        let (lo, hi) = (p[0], p[1]);
        if next_lo < lo {
            append_range(r, next_lo, lo - 1);
        }
        next_lo = hi + 1;
    }
    if next_lo <= MAX_RUNE {
        append_range(r, next_lo, MAX_RUNE);
    }
}

/// Negates the clean class `r` in place.
fn negate_class(r: &mut Vec<i32>) {
    let mut out = Vec::with_capacity(r.len() + 2);
    let mut next_lo = 0;
    for p in r.chunks(2) {
        let (lo, hi) = (p[0], p[1]);
        if next_lo < lo {
            out.extend([next_lo, lo - 1]);
        }
        next_lo = hi + 1;
    }
    if next_lo <= MAX_RUNE {
        out.extend([next_lo, MAX_RUNE]);
    }
    *r = out;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(s: &str) -> Node {
        Node::Literal {
            runes: s.chars().map(|c| c as i32).collect(),
            fold: false,
        }
    }

    /// Go's ParseLiteral, as Go 1.27 gives it for these patterns.
    #[test]
    fn literals() {
        let some = |l: &str, fold| Some((l.to_string(), fold));
        for (pattern, want) in [
            ("foo", some("foo", false)),
            ("(?i)foo", some("FOO", true)),
            ("a{1}", None),
            ("foo.*", None),
            ("^foo", None),
            ("f[o]o", some("foo", false)),
            ("(?i)K", some("K", true)),
            ("", None),
            ("\\x{fffd}x", None),
            ("(foo)", None),
            ("a|a", some("a", false)),
            ("\\.", some(".", false)),
            ("(?i)é", some("É", true)),
            ("[aA]", some("A", true)),
            ("(", None),
        ] {
            assert_eq!(parse_literal(pattern), want, "{pattern}");
        }
    }

    /// Go's Regexp.Equal, which the parser uses only where it can't tell
    /// these apart (factoring compares character classes), so the corpus
    /// can't check it.  (A parser parses once, so the nodes compared are
    /// the parts of a concatenation.)
    #[test]
    fn equal() {
        let parts = |pattern: &str| {
            let mut p = Parser::new(PERL);
            let re = p.parse(pattern).ok().unwrap();
            let re = p.simplify(re);
            let sub = p.res[re].sub.clone();
            (p, sub)
        };
        let (p, s) = parts("$$\\z");
        assert!(p.equal_re(s[0], s[1]));
        assert!(!p.equal_re(s[0], s[2]));
        let (p, s) = parts("a.a(?i:a)");
        assert!(p.equal_re(s[0], s[2]));
        assert!(!p.equal_re(s[0], s[3]));
    }

    #[test]
    fn factoring() {
        // Go factors a|a into a and fo|fa into f[ao].
        assert_eq!(
            parse("^(?:a|a)b"),
            Some(Node::Concat(vec![Node::BeginText, lit("ab")]))
        );
        assert_eq!(
            parse("^(?:fo|fa)"),
            Some(Node::Concat(vec![Node::BeginText, lit("f"), Node::Other]))
        );
        assert_eq!(parse("a|b"), Some(Node::Other));
    }

    #[test]
    fn errors() {
        for p in [
            "a**",
            "(",
            ")",
            "[a",
            "\\8",
            "x{1001}",
            "(?P<>a)",
            "\\C",
            "\\p{Bogus}",
        ] {
            assert_eq!(parse(p), None, "{p}");
        }
    }

    #[test]
    fn limits() {
        // Go's height limit is 1000.
        assert!(parse(&"(".repeat(999).chain_close(999)).is_some());
        assert_eq!(parse(&"(".repeat(1001).chain_close(1001)), None);
    }

    trait ChainClose {
        fn chain_close(self, n: usize) -> String;
    }

    impl ChainClose for String {
        fn chain_close(self, n: usize) -> String {
            self + "a" + &")".repeat(n)
        }
    }
}
