//! The parts of the bytedance/sonic JSON library that Go's JSON reader
//! uses, ported so the Rust reader accepts, rejects and converts exactly the
//! JSON that Go's does.
//!
//! Go's `sio/jsonio` splits its input into values with sonic's
//! `decoder.Skip` (via `pkg/jsonskip`) and parses each value with sonic's
//! `ast.Preorder`.  Both are thin Go wrappers around sonic's native C code,
//! so this module ports the C:
//!
//! * [`skip`]: `decoder.Skip`, from `native/scanning.h` (`skip_one_1`,
//!   `fsm_exec_1`, `skip_string_1`, `skip_positive_1`, `skip_negative_1`,
//!   `do_skip_number`, `advance_string_default`, `advance_ns`,
//!   `advance_dword`).
//! * [`visitor`]: `ast.Preorder` and its `Visitor`, from `ast/visitor.go`,
//!   with the native `value` function it calls (`native/value.c`,
//!   `vnumber_1`, `vstring_1`).
//! * [`unquote`]: `unquote.String`, from `native/unquote.c`.
//!
//! The sonic version is the one in super's `go.mod` at the pin
//! (v1.15.3-0.20260730064818-2a36d6da63e2).  The SIMD code paths of the C
//! are ported as their scalar equivalents.

pub mod skip;
pub mod unquote;
pub mod visitor;

use std::fmt;

/// sonic's `types.ParsingError`.  Only the codes the reader can produce are
/// listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParsingError {
    Eof = 1,
    InvalidChar = 2,
    InvalidEscape = 3,
    InvalidUnicode = 4,
    IntegerOverflow = 5,
    InvalidNumberFmt = 6,
    RecurseExceedMax = 7,
    FloatInfinity = 8,
}

impl ParsingError {
    /// sonic's `ParsingError.Message`.
    pub fn message(self) -> &'static str {
        match self {
            ParsingError::Eof => "eof",
            ParsingError::InvalidChar => "invalid char",
            ParsingError::InvalidEscape => "invalid escape char",
            ParsingError::InvalidUnicode => "invalid unicode escape",
            ParsingError::IntegerOverflow => "integer overflow",
            ParsingError::InvalidNumberFmt => "invalid number format",
            ParsingError::RecurseExceedMax => "recursion exceeded max depth",
            ParsingError::FloatInfinity => "float number is infinity",
        }
    }

    /// Converts a negative native return code (`-ERR_*`) to an error.
    fn from_code(code: i64) -> ParsingError {
        match -code {
            1 => ParsingError::Eof,
            2 => ParsingError::InvalidChar,
            3 => ParsingError::InvalidEscape,
            4 => ParsingError::InvalidUnicode,
            5 => ParsingError::IntegerOverflow,
            6 => ParsingError::InvalidNumberFmt,
            7 => ParsingError::RecurseExceedMax,
            8 => ParsingError::FloatInfinity,
            _ => unreachable!("sonic error code {code}"),
        }
    }
}

/// sonic's `ParsingError.Error`.
impl fmt::Display for ParsingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "json: error when parsing input: {}", self.message())
    }
}

impl std::error::Error for ParsingError {}

// The native error codes (native/types.h), negated in return values.
pub(crate) const ERR_EOF: i64 = 1;
const ERR_INVAL: i64 = 2;
const ERR_ESCAPE: i64 = 3;
const ERR_RECURSE_MAX: i64 = 7;
const ERR_FLOAT_INF: i64 = 8;

/// The maximum nesting depth of `skip` (native/types.h's `MAX_RECURSE`).
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
const MAX_RECURSE: usize = 4096;
/// In a browser, `superdb::MAX_DEPTH`, below what overflows the JavaScript
/// engine's stack.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
const MAX_RECURSE: usize = superdb::MAX_DEPTH;

/// The native `isspace` of `scanning.h` (and Go's `utils.IsSpace`).
fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\r' | b'\n' | b'\t')
}

/// The native `advance_ns`: skips spaces from `*p` and returns the next
/// character, leaving `*p` just past it, or 0 at the end of `src` (a NUL
/// character also returns 0).
fn advance_ns(src: &[u8], p: &mut usize) -> u8 {
    let mut vi = *p;
    while vi < src.len() && is_space(src[vi]) {
        vi += 1;
    }
    if vi >= src.len() {
        *p = vi;
        return 0;
    }
    *p = vi + 1;
    src[vi]
}

/// The native `advance_dword`: checks for the rest of a literal (`null`,
/// `true` with `dec` 1, or `alse` with `dec` 0) at `*p - dec` and returns
/// `ret` or a negative error.
fn advance_dword(src: &[u8], p: &mut usize, dec: usize, ret: i64, lit: &[u8; 4]) -> i64 {
    if *p + 4 > src.len() + dec {
        *p = src.len();
        return -ERR_EOF;
    }
    let start = *p - dec;
    if &src[start..start + 4] == lit {
        *p += 4 - dec;
        ret
    } else {
        *p = start;
        let mut i = 0;
        while i < 4 && src[*p] == lit[i] {
            *p += 1;
            i += 1;
        }
        -ERR_INVAL
    }
}

/// The native `advance_string_default`: finds the end of the string whose
/// contents start at `p`, returning the index just past its closing quote
/// (or `-ERR_EOF`) and setting `ep` to the index of the first backslash in
/// it, if any, else -1.
/// A byte of ones in each byte of a word.
const LO: u64 = 0x0101_0101_0101_0101;

/// A word with the high bit of the first zero byte of `w` (in memory
/// order) set, and maybe of bytes after it, or zero if it has none.
#[inline]
fn has_zero_byte(w: u64) -> u64 {
    w.wrapping_sub(LO) & !w & (LO << 7)
}

fn advance_string(src: &[u8], p: usize, ep: &mut i64) -> i64 {
    *ep = -1;
    if p >= src.len() {
        return -ERR_EOF;
    }
    let mut i = p;
    while i < src.len() {
        // Skip the bytes before the next quote or backslash, eight at a
        // time.
        while i + 8 <= src.len() {
            let w = u64::from_le_bytes(src[i..i + 8].try_into().unwrap());
            let m = has_zero_byte(w ^ (u64::from(b'"') * LO))
                | has_zero_byte(w ^ (u64::from(b'\\') * LO));
            if m != 0 {
                i += (m.trailing_zeros() / 8) as usize;
                break;
            }
            i += 8;
        }
        if i >= src.len() {
            break;
        }
        match src[i] {
            b'"' => return (i + 1) as i64,
            b'\\' => {
                if *ep == -1 {
                    *ep = i as i64;
                }
                if i + 1 >= src.len() {
                    return -ERR_EOF;
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    -ERR_EOF
}
