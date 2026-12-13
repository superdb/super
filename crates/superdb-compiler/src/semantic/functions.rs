//! What the semantic pass needs to know about built-in functions.
//!
//! Go gets these from the runtime: `runtime/expr/function.New` (only for
//! its argument checks), `function.CheckArgCount`, `function.HasBoolResult`,
//! the `agg` package's `IsAggFunc`, `NumParams` and `CheckParams`,
//! `pkg/reglob`, `likeexpr.ToRegexp`, `expr.CompileRegexp`,
//! `dateparse.ParseAny` and `dbid.ParseCommittish`.  The runtime isn't
//! ported yet, so this module holds just the tables and checks.

use superdb::Value;

use super::evaluator::Val;

/// Go's `function.New` without the function: the error it returns for a call
/// of name with narg arguments.
pub fn check_new(name: &str, narg: usize) -> Result<(), String> {
    let (argmin, argmax): (i64, i64) = match name {
        "abs" | "acos" | "asin" | "atan" | "base64" | "ceil" | "cos" | "superdefuse" | "error"
        | "exp" | "flatten" | "floor" | "has_error" | "hash" | "hex" | "is_error"
        | "json_stringify" | "keys" | "kind" | "len" | "length" | "log" | "lower" | "nameof"
        | "nest_dotted" | "ok" | "optionize" | "parse_sup" | "parse_uri" | "paths" | "round"
        | "sin" | "some" | "sqrt" | "sum_type" | "supertypeof" | "tan" | "trim" | "typename"
        | "typeof" | "defuse" | "under" | "unwrap" | "unflatten" | "upper" | "values" => (1, 1),
        "atan2" | "bucket" | "cast" | "cidr_match" | "date_part" | "downcast" | "grep" | "has"
        | "is" | "levenshtein" | "nullif" | "position" | "pow" | "regexp" | "split"
        | "strftime" | "upcast" | "named_type" => (2, 2),
        "coalesce" | "concat" | "greatest" | "least" => (1, -1),
        "compare" | "grok" => (2, 3),
        "join" | "network_of" => (1, 2),
        "uuid" | "now" | "pi" => (0, 0),
        "regexp_replace" | "replace" => (3, 3),
        "array_type" | "set_type" | "error_type" | "super_type" | "option_type" | "record_type"
        | "map_type" | "union_type" | "enum_type" => (1, 1),
        _ => return Err("no such function".into()),
    };
    check_arg_count(narg, argmin, argmax)
}

/// Go's `function.CheckArgCount`.
pub fn check_arg_count(narg: usize, argmin: i64, argmax: i64) -> Result<(), String> {
    let narg = narg as i64;
    if argmin != -1 && narg < argmin {
        return Err("too few arguments".into());
    }
    if argmax != -1 && narg > argmax {
        return Err("too many arguments".into());
    }
    Ok(())
}

/// Go's `function.HasBoolResult`.
pub fn has_bool_result(name: &str) -> bool {
    matches!(
        name,
        "grep" | "has" | "has_error" | "is" | "is_error" | "is_ok" | "missing" | "cidr_match"
    )
}

/// Go's `agg.IsAggFunc`.
pub fn is_agg_func(name: &str) -> bool {
    matches!(
        name,
        "count"
            | "any"
            | "avg"
            | "median"
            | "quantile"
            | "array_agg"
            | "fuse"
            | "dcount"
            | "superfuse"
            | "sum"
            | "min"
            | "max"
            | "union"
            | "collect"
            | "collect_map"
            | "and"
            | "or"
    )
}

/// Go's `agg.NumParams`.
pub fn agg_num_params(op: &str) -> i64 {
    if op == "quantile" { 1 } else { 0 }
}

/// Go's `agg.CheckParams`.
pub fn agg_check_params(op: &str, params: &[Val]) -> Result<(), String> {
    let n = agg_num_params(op) as usize;
    if params.len() < n {
        return Err(format!("{op}: requires {} arguments", n + 1));
    }
    if params.len() > n {
        return Err(format!("{op}: too many arguments"));
    }
    if op == "quantile" {
        quantile_param(&params[0].val)?;
    }
    Ok(())
}

fn quantile_param(val: &Value) -> Result<f64, String> {
    let err = || "quantile: second argument must be a number from 0 to 1".to_string();
    let mut val = val;
    while let Value::Named(_, v) | Value::Ref(_, v) = val {
        val = v;
    }
    let q = match val {
        Value::Uint8(v) => *v as f64,
        Value::Uint16(v) => *v as f64,
        Value::Uint32(v) => *v as f64,
        Value::Uint64(v) => *v as f64,
        Value::Int8(v) => *v as f64,
        Value::Int16(v) => *v as f64,
        Value::Int32(v) => *v as f64,
        Value::Int64(v) => *v as f64,
        Value::Float16(v) | Value::Float32(v) => *v as f64,
        Value::Float64(v) => *v,
        _ => return Err(err()),
    };
    if q.is_nan() || !(0.0..=1.0).contains(&q) {
        return Err(err());
    }
    Ok(q)
}

/// Go's `reglob.Reglob`.
pub fn reglob(glob: &str) -> String {
    let s = glob.as_bytes();
    let mut re: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        match c {
            b'/' | b'$' | b'^' | b'+' | b'.' | b'(' | b')' | b'=' | b'!' | b'|' => {
                re.push(b'\\');
                re.push(c);
            }
            // Extended globs are off, so these are dropped.
            b'?' | b']' | b'[' | b'{' | b'}' => {}
            b',' => {
                re.push(b'\\');
                re.push(c);
            }
            b'\\' => {
                if s.len() > i + 1 && s[i + 1] == b'*' {
                    i += 1;
                    re.extend_from_slice(b"\\*");
                } else {
                    re.push(c);
                }
            }
            b'*' => {
                while s.len() > i + 1 && s[i + 1] == b'*' {
                    i += 1;
                }
                re.extend_from_slice(b".*");
            }
            _ => re.push(c),
        }
        i += 1;
    }
    format!("^{}$", String::from_utf8_lossy(&re))
}

/// Go's `regexp.QuoteMeta`.
fn quote_meta(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if "\\.+*?()|[]{}^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Go's `likeexpr.ToRegexp`.
pub fn like_to_regexp(pat: &str, escape: char, escape_itself: bool) -> String {
    let src: Vec<char> = pat.chars().collect();
    let mut buf = String::new();
    let mut ret = String::from("^");
    let mut i = 0;
    while i < src.len() {
        let c = src[i];
        if c == escape {
            if i + 1 == src.len() {
                buf.push(c);
                break;
            }
            let next = src[i + 1];
            if next == '_' || next == '%' {
                i += 1;
            } else if next == escape {
                i += 1;
                if !escape_itself {
                    buf.push(c);
                }
            }
            buf.push(src[i]);
        } else if c == '_' {
            ret.push_str(&quote_meta(&buf));
            ret.push('.');
            buf.clear();
        } else if c == '%' {
            ret.push_str(&quote_meta(&buf));
            ret.push_str(".*?");
            buf.clear();
        } else {
            buf.push(c);
        }
        i += 1;
    }
    ret.push_str(&quote_meta(&buf));
    ret.push('$');
    ret
}

/// Go's `expr.CompileRegexp`, for its error only.  Go's error is a
/// `regexp/syntax` error, whose code we approximate from the regex crate's.
pub fn compile_regexp(pattern: &str) -> Result<(), String> {
    match regex::Regex::new(pattern) {
        Ok(_) => Ok(()),
        Err(err) => {
            let msg = err.to_string();
            let code = if msg.contains("unclosed group") {
                "missing closing )"
            } else if msg.contains("unopened group") {
                "unexpected )"
            } else if msg.contains("unclosed character class") {
                "missing closing ]"
            } else if msg.contains("repetition operator missing expression") {
                "missing argument to repetition operator"
            } else if msg.contains("invalid character class range") {
                "invalid character class range"
            } else if msg.contains("unrecognized escape") || msg.contains("incomplete escape") {
                "invalid escape sequence"
            } else if msg.contains("repetition quantifier") || msg.contains("decimal") {
                "invalid repeat count"
            } else if msg.contains("capture group name") {
                "invalid named capture"
            } else {
                "invalid or unsupported Perl syntax"
            };
            Err(format!("error parsing regexp: {code}: `{pattern}`"))
        }
    }
}

/// Go's `dateparse.ParseAny`, for the layouts the corpus uses: a date, a
/// date and time separated by a space or T, and RFC 3339.  It returns
/// nanoseconds since the epoch.  Anything else gets dateparse's error.
pub fn date_parse_any(s: &str) -> Result<i64, String> {
    let err = || format!("Could not find format for {}", super::scope::quote(s));
    let b = s.as_bytes();
    let is_date = b.len() >= 10
        && b[..10].iter().enumerate().all(|(k, c)| {
            if k == 4 || k == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        });
    if !is_date {
        return Err(err());
    }
    let text = if b.len() == 10 {
        format!("{s}T00:00:00Z")
    } else {
        let (date, rest) = s.split_at(10);
        let rest = rest.strip_prefix([' ', 'T']).ok_or_else(err)?;
        let has_zone =
            rest.ends_with('Z') || rest[rest.len().saturating_sub(6)..].starts_with(['+', '-']);
        if has_zone {
            format!("{date}T{rest}")
        } else {
            format!("{date}T{rest}Z")
        }
    };
    match superdb::sup::parse_value(&superdb::Context::new(), &text) {
        Ok(Value::Timestamp(ts)) => Ok(ts),
        _ => Err(err()),
    }
}

/// Go's `dbid.ParseCommittish`, for its error only.
pub fn parse_committish(committish: &str) -> Result<(), String> {
    if committish.is_empty() {
        return Err("empty table and branch".into());
    }
    if committish.contains('\'') {
        return Err("table and branch names may not contain single quote characters".into());
    }
    Ok(())
}

/// Go's `strconv.ParseFloat(s, 64)` for the decimal forms of literals.
pub fn go_parse_float(s: &str) -> Option<f64> {
    s.parse().ok()
}

/// Go's `strconv.FormatFloat(f, 'f', -1, 64)`.
pub fn format_float_g(f: f64) -> String {
    format!("{f}")
}
