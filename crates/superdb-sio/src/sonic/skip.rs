//! sonic's `decoder.Skip` (native `skip_one` with flags 0), which Go's
//! `pkg/jsonskip.Skip` calls.

use super::{
    ERR_EOF, ERR_INVAL, ERR_RECURSE_MAX, MAX_RECURSE, advance_dword, advance_ns, advance_string,
};

/// Skips the first JSON value in `b`.  It returns the offset of the
/// value's first byte and the offset just past its end, or a negative start
/// if `b` doesn't begin with a complete, valid JSON value (after optional
/// spaces).
///
/// The value is checked for JSON syntax except that strings may hold any
/// bytes (escapes and UTF-8 aren't checked), and a number is only as long
/// as it is valid (e.g., `01` is the value `0` followed by `1`).  Nesting
/// deeper than 4096 is an error.
pub fn skip(b: &[u8]) -> (i64, usize) {
    skip_with(b, &mut Vec::new())
}

/// [`skip`] with `stack` for the state machine's stack, which saves
/// allocating one for each value.
pub fn skip_with(b: &[u8], stack: &mut Vec<u8>) -> (i64, usize) {
    let mut p = 0;
    stack.clear();
    stack.push(FSM_VAL);
    let mut m = StateMachine {
        vt: std::mem::take(stack),
    };
    let ret = fsm_exec(&mut m, b, &mut p);
    *stack = m.vt;
    (ret, p)
}

// The states of the native state machine (scanning.h).
const FSM_VAL: u8 = 0;
const FSM_ARR: u8 = 1;
const FSM_OBJ: u8 = 2;
const FSM_KEY: u8 = 3;
const FSM_ELEM: u8 = 4;
const FSM_ARR_0: u8 = 5;
const FSM_OBJ_0: u8 = 6;

struct StateMachine {
    vt: Vec<u8>,
}

impl StateMachine {
    fn push(&mut self, vt: u8) -> i64 {
        if self.vt.len() >= MAX_RECURSE {
            -ERR_RECURSE_MAX
        } else {
            self.vt.push(vt);
            0
        }
    }

    fn repl(&mut self, vt: u8) {
        *self.vt.last_mut().unwrap() = vt;
    }

    fn drop(&mut self) {
        self.vt.pop();
    }
}

macro_rules! xerr {
    ($e:expr) => {{
        let r: i64 = $e;
        if r < 0 {
            return r;
        }
    }};
}

/// The native `fsm_exec_1`.
fn fsm_exec(m: &mut StateMachine, src: &[u8], p: &mut usize) -> i64 {
    let mut vi: i64 = -1;
    while let Some(&vt) = m.vt.last() {
        let ch = advance_ns(src, p);
        if ch == 0 {
            return -ERR_EOF;
        }
        if vi == -1 {
            vi = *p as i64 - 1;
        }
        match vt {
            FSM_ARR => {
                match ch {
                    b']' => m.drop(),
                    b',' => xerr!(m.push(FSM_VAL)),
                    _ => return -ERR_INVAL,
                }
                continue;
            }
            FSM_OBJ => {
                match ch {
                    b'}' => m.drop(),
                    b',' => xerr!(m.push(FSM_KEY)),
                    _ => return -ERR_INVAL,
                }
                continue;
            }
            FSM_KEY => {
                if ch != b'"' {
                    return -ERR_INVAL;
                }
                m.repl(FSM_ELEM);
                xerr!(skip_string(src, p));
                continue;
            }
            FSM_ELEM => {
                if ch != b':' {
                    return -ERR_INVAL;
                }
                m.repl(FSM_VAL);
                continue;
            }
            FSM_ARR_0 => {
                if ch == b']' {
                    m.drop();
                    continue;
                }
                m.repl(FSM_ARR);
            }
            FSM_OBJ_0 => match ch {
                b'}' => {
                    m.drop();
                    continue;
                }
                b'"' => {
                    m.repl(FSM_OBJ);
                    xerr!(skip_string(src, p));
                    xerr!(m.push(FSM_ELEM));
                    continue;
                }
                _ => return -ERR_INVAL,
            },
            _ => m.drop(),
        }
        // Simple values.
        match ch {
            b'0'..=b'9' => xerr!(skip_positive(src, p)),
            b'-' => xerr!(skip_negative(src, p)),
            b'n' => xerr!(advance_dword(src, p, 1, *p as i64 - 1, b"null")),
            b't' => xerr!(advance_dword(src, p, 1, *p as i64 - 1, b"true")),
            b'f' => xerr!(advance_dword(src, p, 0, *p as i64 - 1, b"alse")),
            b'[' => xerr!(m.push(FSM_ARR_0)),
            b'{' => xerr!(m.push(FSM_OBJ_0)),
            b'"' => xerr!(skip_string(src, p)),
            _ => return -ERR_INVAL,
        }
    }
    vi
}

/// The native `skip_string_1` (without string validation): `*p` is just
/// past the opening quote.
fn skip_string(src: &[u8], p: &mut usize) -> i64 {
    let q = *p as i64 - 1;
    let mut ep = -1;
    let e = advance_string(src, *p, &mut ep);
    if e < 0 {
        // The native code sets *p to the error position, which the reader
        // doesn't use.
        *p = src.len();
        return e;
    }
    *p = e as usize;
    q
}

/// The native `skip_negative_1`: `*p` is just past the '-'.
fn skip_negative(src: &[u8], p: &mut usize) -> i64 {
    let i = *p;
    if i >= src.len() || !src[i].is_ascii_digit() {
        return -ERR_INVAL;
    }
    let r = do_skip_number(&src[i..]);
    if r < 0 {
        return -ERR_INVAL;
    }
    *p += r as usize;
    i as i64 - 1
}

/// The native `skip_positive_1`: `*p` is just past the first digit.
fn skip_positive(src: &[u8], p: &mut usize) -> i64 {
    let i = *p - 1;
    let r = do_skip_number(&src[i..]);
    if r < 0 {
        return -ERR_INVAL;
    }
    *p = i + r as usize;
    i as i64
}

/// The native `do_skip_number`: returns the length of the number (without
/// sign) at the start of `s`, which starts with a digit, or a negative
/// value if it is malformed.  A number ends at the first byte that isn't a
/// digit, '.', 'e', 'E', '+' or '-'; it may hold at most one '.', one
/// exponent mark, and one sign, which must follow the exponent mark.  A
/// leading '0' not followed by '.', 'e' or 'E' is a whole number.
pub(crate) fn do_skip_number(s: &[u8]) -> i64 {
    if s.is_empty() {
        return -1;
    }
    if s[0] == b'0' && (s.len() == 1 || !matches!(s[1], b'.' | b'e' | b'E')) {
        return 1;
    }
    let (mut di, mut ei, mut si): (i64, i64, i64) = (-1, -1, -1);
    let mut n = 0;
    while n < s.len() {
        let slot = match s[n] {
            b'0'..=b'9' => {
                n += 1;
                continue;
            }
            b'.' => &mut di,
            b'e' | b'E' => &mut ei,
            b'+' | b'-' => &mut si,
            _ => break,
        };
        if *slot != -1 {
            return -1;
        }
        *slot = n as i64;
        n += 1;
    }
    let last = n as i64 - 1;
    // Three checks, as in native/scanning.c.
    #[allow(clippy::if_same_then_else)]
    if di == 0 || si == 0 || ei == 0 || di == last || si == last || ei == last {
        -1
    } else if si > 0 && ei != si - 1 {
        -1
    } else if di >= 0 && ei >= 0 && di >= ei - 1 {
        -1
    } else {
        n as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> (i64, usize) {
        skip(s.as_bytes())
    }

    #[test]
    fn values() {
        assert_eq!(ok(" 1 "), (1, 2));
        assert_eq!(ok("01"), (0, 1));
        assert_eq!(ok("-01"), (0, 2));
        assert_eq!(ok("[1, {\"a\":\"\\\"\"}]x"), (0, 15));
        assert_eq!(ok("\n\"abc\"\n").1, 6);
        assert_eq!(ok("nullx"), (0, 4));
        assert_eq!(ok("false"), (0, 5));
    }

    #[test]
    fn errors() {
        for s in [
            "", " ", "[1,]", "[01]", "1.", "1.e5", "1e5.0", "1e", "1e+", "-", "-a", "tru", "nul",
            "\"abc", "{\"a\"}", "{\"a\":}", "{1:2}", "[1 2]", "\0", "1.5.5", "1-2",
        ] {
            assert!(ok(s).0 < 0, "{s:?}");
        }
    }

    #[test]
    fn depth() {
        let deep = |n| "[".repeat(n) + &"]".repeat(n);
        assert!(ok(&deep(4096)).0 >= 0);
        assert!(ok(&deep(4097)).0 < 0);
    }
}
