//! Grok (Go's `runtime/expr/function` `grok.go` and the grok pattern
//! library `pkg/grok`, which Go adapted from
//! github.com/logrusorgru/grokky).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use superdb::{Field, Type};
use superdb_vector::scode::Builder;
use superdb_vector::types::type_under;
use superdb_vector::{
    Any, Combiner, Const, DynamicValueBuilder, Error as ErrorVec, StringVec, pick, string_value,
    under,
};

use super::goregexp::{ErrorCode, Regexp, SyntaxError, translate};
use super::{Function, Spec};
use crate::context::Context;
use crate::expr::{CATCH_ALL, catch_first};

/// The function `name` if it's one of this module's.
pub(super) fn lookup(rctx: &Arc<Context>, name: &str) -> Option<Spec> {
    match name {
        "grok" => Some(Spec::new(Grok::new(rctx.clone()), 2, 3)),
        _ => None,
    }
}

/// Go's `Grok`: parses a string with a grok pattern into a record of the
/// pattern's named fields.
///
/// Go's `Grok` crashes on arguments of a named string type; here they're
/// strings.
pub struct Grok {
    rctx: Arc<Context>,
    hosts: HashMap<String, GrokHost>,
}

impl Grok {
    fn new(rctx: Arc<Context>) -> Grok {
        Grok {
            rctx,
            hosts: HashMap::new(),
        }
    }

    fn error(&self, msg: &str, vec: &Any) -> Any {
        ErrorVec::new_wrapped(&self.rctx.sctx, &format!("grok: {msg}"), vec).into()
    }

    fn error_vec(&self, msgs: &[String], index: &[u32], vec: &Any) -> Any {
        let mut s = StringVec::new_empty(0);
        for m in msgs {
            s.append(&format!("grok: {m}"));
        }
        ErrorVec::new_vec_wrapped(&self.rctx.sctx, s.into(), pick(vec, index)).into()
    }

    /// Go's `getHost`.
    fn host(&mut self, defs: &str) -> Result<&mut GrokHost, String> {
        if !self.hosts.contains_key(defs) {
            let mut host = Host::new_base();
            host.add_from_reader(defs)?;
            self.hosts.insert(
                defs.to_string(),
                GrokHost {
                    host,
                    patterns: HashMap::new(),
                },
            );
        }
        Ok(self.hosts.get_mut(defs).expect("host"))
    }
}

/// Go's `host`: a host and the patterns compiled from it.
struct GrokHost {
    host: Host,
    patterns: HashMap<String, Result<Arc<Pattern>, String>>,
}

impl GrokHost {
    /// Go's `getPattern`.  Unlike Go, errors are cached too.
    fn pattern(&mut self, pattern: &str) -> Result<Arc<Pattern>, String> {
        if let Some(p) = self.patterns.get(pattern) {
            return p.clone();
        }
        let p = self.host.compile(pattern).map(Arc::new);
        self.patterns.insert(pattern.to_string(), p.clone());
        p
    }
}

impl Function for Grok {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = self.rctx.sctx.clone();
        if let Some(vec) = catch_first(&sctx, CATCH_ALL, args, "grok") {
            return vec;
        }
        let (pattern_arg, input_arg) = (&args[0], &args[1]);
        let def_arg = match args.get(2) {
            Some(arg) => arg.clone(),
            None => Const::new_string("", args[0].len()).into(),
        };
        if *type_under(&def_arg.typ()) != Type::STRING {
            return self.error("definitions argument must be a string", &def_arg);
        }
        if *type_under(&pattern_arg.typ()) != Type::STRING {
            return self.error("pattern argument must be a string", pattern_arg);
        }
        if *type_under(&input_arg.typ()) != Type::STRING {
            return self.error("input argument must be a string", input_arg);
        }
        let mut builder = DynamicValueBuilder::new();
        let (mut def_errs, mut pat_errs) = (Vec::new(), Vec::new());
        let (mut def_errs_idx, mut pat_errs_idx, mut in_errs_idx) =
            (Vec::new(), Vec::new(), Vec::new());
        let mut b = Builder::new();
        for i in 0..pattern_arg.len() {
            let def = string_value(under(&def_arg), i);
            let host = match self.host(&def) {
                Ok(host) => host,
                Err(err) => {
                    def_errs.push(err);
                    def_errs_idx.push(i);
                    continue;
                }
            };
            let pat = string_value(under(pattern_arg), i);
            let p = match host.pattern(&pat) {
                Ok(p) => p,
                Err(err) => {
                    pat_errs.push(err);
                    pat_errs_idx.push(i);
                    continue;
                }
            };
            let input = string_value(under(input_arg), i);
            let Some((keys, vals)) = p.parse_key_values(&input) else {
                in_errs_idx.push(i);
                continue;
            };
            let fields = keys.iter().map(|&k| Field::new(k, Type::STRING)).collect();
            let typ = sctx.must_lookup_type_record(fields);
            b.reset();
            for s in vals {
                b.append(s.as_bytes());
            }
            builder.write(&typ, b.bytes());
        }
        let mut combiner = Combiner::new(builder.build(&sctx));
        if !def_errs_idx.is_empty() {
            let err = self.error_vec(&def_errs, &def_errs_idx, &def_arg);
            combiner.add(def_errs_idx, err);
        }
        if !pat_errs_idx.is_empty() {
            let err = self.error_vec(&pat_errs, &pat_errs_idx, pattern_arg);
            combiner.add(pat_errs_idx, err);
        }
        if !in_errs_idx.is_empty() {
            let err = self.error(
                "value does not match pattern",
                &pick(input_arg, &in_errs_idx),
            );
            combiner.add(in_errs_idx, err);
        }
        combiner.result()
    }
}

/// Go's `ErrEmptyName`.
const ERR_EMPTY_NAME: &str = "an empty name";
/// Go's `ErrEmptyExpression`.
const ERR_EMPTY_EXPRESSION: &str = "an empty expression";
/// Go's `ErrAlreadyExist`.
const ERR_ALREADY_EXIST: &str = "the pattern already exist";
/// Go's `ErrNotExist`.
const ERR_NOT_EXIST: &str = "pattern doesn't exist";

/// The longest expression a pattern may expand to.  Go has no limit, so
/// patterns that refer to each other can expand exponentially until it
/// runs out of memory.
const MAX_EXPR: usize = 4 << 20;

fn go_regexp(expr: &str) -> Regexp {
    Regexp::compile(expr).expect("valid regexp")
}

static PATTERN_REGEXP: LazyLock<Regexp> =
    LazyLock::new(|| go_regexp(r"\%\{(\w+)(\:([\w\[\]\.]+)(\:(\w+))?)?}"));
static NON_CAP_LEFT: LazyLock<Regexp> = LazyLock::new(|| go_regexp(r"\(\?[imsU\-]*\:"));
static NON_CAP_FLAGS: LazyLock<Regexp> = LazyLock::new(|| go_regexp(r"\(?[imsU\-]+\)"));
static LINE_REGEXP: LazyLock<Regexp> = LazyLock::new(|| go_regexp(r"^(\w+)\s+(.+)$"));

/// The base patterns (Go's `NewBase`).
static BASE: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    BASE_PATTERNS
        .iter()
        .map(|(name, expr)| (name.to_string(), expr.to_string()))
        .collect()
});

/// A collection of named patterns (Go's `Host`).
#[derive(Clone, Default)]
pub struct Host(HashMap<String, String>);

/// A pattern expanded but not compiled.
struct Expanded {
    expr: String,
    num_subexp: usize,
    /// The group number of each semantic (field) name.
    s: HashMap<String, i64>,
}

/// The patterns expanded so far, by name.
type Memo = HashMap<String, Arc<Expanded>>;

/// A compiled pattern (Go's `Pattern`).
pub struct Pattern {
    re: Regexp,
    order: HashMap<i64, String>,
}

impl Host {
    /// Go's `NewBase`: a host with the base patterns.
    pub fn new_base() -> Host {
        Host(BASE.clone())
    }

    /// Go's `Add`.
    pub fn add(&mut self, name: &str, expr: &str) -> Result<(), String> {
        if name.is_empty() {
            return Err(ERR_EMPTY_NAME.to_string());
        }
        if expr.is_empty() {
            return Err(ERR_EMPTY_EXPRESSION.to_string());
        }
        if self.0.contains_key(name) {
            return Err(ERR_ALREADY_EXIST.to_string());
        }
        self.compile_external(expr, &mut HashMap::new())?;
        self.0.insert(name.to_string(), expr.to_string());
        Ok(())
    }

    /// Go's `compile`, remembering the patterns expanded in `memo`
    /// (Go expands a pattern each time it's referred to, which takes time
    /// exponential in the depth of references).
    fn compile_name(&self, name: &str, memo: &mut Memo) -> Result<Arc<Expanded>, String> {
        if let Some(p) = memo.get(name) {
            return Ok(p.clone());
        }
        let Some(expr) = self.0.get(name) else {
            return Err(ERR_NOT_EXIST.to_string());
        };
        let p = Arc::new(superdb_vector::stack::grow(|| {
            self.compile_external(expr, memo)
        })?);
        memo.insert(name.to_string(), p.clone());
        Ok(p)
    }

    /// Go's `compileExternal`, which expands the pattern references in
    /// `expr`, without compiling the result (only checking its syntax).
    fn compile_external(&self, expr: &str, memo: &mut Memo) -> Result<Expanded, String> {
        let subs = PATTERN_REGEXP.find_all(expr);
        let mut ts = HashSet::new();
        for &(start, end) in &subs {
            let (name, sem) = split(&expr[start..end]);
            if !self.0.contains_key(name) {
                return Err(format!("the '{name}' pattern doesn't exist"));
            }
            ts.insert(sem);
        }
        let num_subexp = |expr: &str| match translate(expr) {
            Ok(t) => Ok(t.names.len() - 1),
            Err(err) => Err(err.to_string()),
        };
        if subs.is_empty() {
            return Ok(Expanded {
                expr: expr.to_string(),
                num_subexp: num_subexp(expr)?,
                s: HashMap::new(),
            });
        }
        let mut msi = HashMap::new();
        let mut order: i64 = 1;
        let mut b = String::new();
        let mut last = 0;
        for &(start, end) in &subs {
            let spl_part = &expr[last..start];
            order += cap_count(spl_part);
            let (sub_name, sub_sem) = split(&expr[start..end]);
            let p = self.compile_name(sub_name, memo)?;
            if !sub_sem.is_empty() {
                msi.insert(sub_sem.to_string(), order);
            }
            b.push_str(spl_part);
            b.push('(');
            b.push_str(&p.expr);
            b.push(')');
            if b.len() > MAX_EXPR {
                return Err(SyntaxError {
                    code: ErrorCode::Large,
                    expr: expr.to_string(),
                }
                .to_string());
            }
            // Add the sub's semantics to this one's.
            for (k, v) in &p.s {
                if !ts.contains(k.as_str()) {
                    msi.insert(k.clone(), order + v);
                }
            }
            order += p.num_subexp as i64 + 1;
            last = end;
        }
        b.push_str(&expr[last..]);
        Ok(Expanded {
            num_subexp: num_subexp(&b)?,
            expr: b,
            s: msi,
        })
    }

    /// Go's `Compile`: compiles `expr` without adding it to the host.
    pub fn compile(&self, expr: &str) -> Result<Pattern, String> {
        if expr.is_empty() {
            return Err(ERR_EMPTY_EXPRESSION.to_string());
        }
        let p = self.compile_external(expr, &mut HashMap::new())?;
        let re = Regexp::compile(&p.expr).map_err(|err| err.to_string())?;
        let order = p.s.into_iter().map(|(k, v)| (v, k)).collect();
        Ok(Pattern { re, order })
    }

    /// Go's `AddFromReader`: adds the patterns defined by the lines of
    /// `defs`, each a name, white space, and an expression.
    pub fn add_from_reader(&mut self, defs: &str) -> Result<(), String> {
        let mut rest = defs;
        while !rest.is_empty() {
            // Go's bufio.ScanLines, with its limit on the length of a line.
            let (mut line, next) = match rest.find('\n') {
                Some(k) => (&rest[..k], &rest[k + 1..]),
                None => (rest, ""),
            };
            if line.len() >= 64 * 1024 {
                return Err("bufio.Scanner: token too long".to_string());
            }
            if let Some(l) = line.strip_suffix('\r') {
                line = l;
            }
            if let Some(sub) = LINE_REGEXP.find_submatch(line) {
                self.add(sub[1], sub[2])?;
            }
            rest = next;
        }
        Ok(())
    }
}

impl Pattern {
    /// Go's `ParseKeyValues`: the names and values of the pattern's fields
    /// that matched `input`, or `None` if it doesn't match.
    pub fn parse_key_values<'a>(&self, input: &'a str) -> Option<(Vec<&str>, Vec<&'a str>)> {
        let a = self.re.find_submatch_index(input)?;
        let mut keys = Vec::new();
        let mut vals = Vec::new();
        for (i, m) in a.iter().enumerate() {
            let Some(key) = self.order.get(&(i as i64)) else {
                continue;
            };
            let Some((start, end)) = m else {
                continue;
            };
            keys.push(key.as_str());
            vals.push(&input[*start..*end]);
        }
        Some((keys, vals))
    }
}

/// Go's `split`: the pattern name and semantic of a `%{...}` reference.
fn split(s: &str) -> (&str, &str) {
    let ss = PATTERN_REGEXP.find_submatch(s).unwrap_or_default();
    (
        ss.get(1).copied().unwrap_or(""),
        ss.get(3).copied().unwrap_or(""),
    )
}

/// Go's `capCount`: an estimate of the number of capture groups in `s`
/// (which can be negative).
fn cap_count(s: &str) -> i64 {
    let left = s.matches('(').count();
    let non_cap_left = NON_CAP_LEFT.find_all(s).len();
    let non_cap_both = NON_CAP_FLAGS.find_all(s).len();
    let escaped = s.matches(r"\(").count();
    left as i64 - non_cap_left as i64 - non_cap_both as i64 - escaped as i64
}

/// Go's base patterns (`pkg/grok/base.go`).
static BASE_PATTERNS: &[(&str, &str)] = &[
    ("USERNAME", r#"[a-zA-Z0-9._-]+"#),
    ("USER", r#"%{USERNAME}"#),
    ("EMAILLOCALPART", r#"[a-zA-Z][a-zA-Z0-9_.+-=:]+"#),
    (
        "HOSTNAME",
        r#"\b[0-9A-Za-z][0-9A-Za-z-]{0,62}(?:\.[0-9A-Za-z][0-9A-Za-z-]{0,62})*(\.?|\b)"#,
    ),
    ("EMAILADDRESS", r#"%{EMAILLOCALPART}@%{HOSTNAME}"#),
    ("HTTPDUSER", r#"%{EMAILADDRESS}|%{USER}"#),
    ("INT", r#"[+-]?(?:[0-9]+)"#),
    (
        "BASE10NUM",
        r#"[+-]?(?:(?:[0-9]+(?:\.[0-9]+)?)|(?:\.[0-9]+))"#,
    ),
    ("NUMBER", r#"%{BASE10NUM}"#),
    ("BASE16NUM", r#"[+-]?(?:0x)?(?:[0-9A-Fa-f]+)"#),
    (
        "BASE16FLOAT",
        r#"\b[+-]?(?:0x)?(?:(?:[0-9A-Fa-f]+(?:\.[0-9A-Fa-f]*)?)|(?:\.[0-9A-Fa-f]+))\b"#,
    ),
    ("POSINT", r#"\b[1-9][0-9]*\b"#),
    ("NONNEGINT", r#"\b[0-9]+\b"#),
    ("WORD", r#"\b\w+\b"#),
    ("NOTSPACE", r#"\S+"#),
    ("SPACE", r#"\s*"#),
    ("DATA", r#".*?"#),
    ("GREEDYDATA", r#".*"#),
    (
        "QUOTEDSTRING",
        r#"("(\\.|[^\\"]+)+")|""|('(\\.|[^\\']+)+')|''|(`(\\.|[^\\`]+)+`)|``"#,
    ),
    (
        "UUID",
        r#"[A-Fa-f0-9]{8}-(?:[A-Fa-f0-9]{4}-){3}[A-Fa-f0-9]{12}"#,
    ),
    ("CISCOMAC", r#"(?:[A-Fa-f0-9]{4}\.){2}[A-Fa-f0-9]{4}"#),
    ("WINDOWSMAC", r#"(?:[A-Fa-f0-9]{2}-){5}[A-Fa-f0-9]{2}"#),
    ("COMMONMAC", r#"(?:[A-Fa-f0-9]{2}:){5}[A-Fa-f0-9]{2}"#),
    ("MAC", r#"%{CISCOMAC}|%{WINDOWSMAC}|%{COMMONMAC}"#),
    (
        "IPV6",
        r#"((([0-9A-Fa-f]{1,4}:){7}([0-9A-Fa-f]{1,4}|:))|(([0-9A-Fa-f]{1,4}:){6}(:[0-9A-Fa-f]{1,4}|((25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(\.(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3})|:))|(([0-9A-Fa-f]{1,4}:){5}(((:[0-9A-Fa-f]{1,4}){1,2})|:((25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(\.(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3})|:))|(([0-9A-Fa-f]{1,4}:){4}(((:[0-9A-Fa-f]{1,4}){1,3})|((:[0-9A-Fa-f]{1,4})?:((25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(\.(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}))|:))|(([0-9A-Fa-f]{1,4}:){3}(((:[0-9A-Fa-f]{1,4}){1,4})|((:[0-9A-Fa-f]{1,4}){0,2}:((25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(\.(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}))|:))|(([0-9A-Fa-f]{1,4}:){2}(((:[0-9A-Fa-f]{1,4}){1,5})|((:[0-9A-Fa-f]{1,4}){0,3}:((25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(\.(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}))|:))|(([0-9A-Fa-f]{1,4}:){1}(((:[0-9A-Fa-f]{1,4}){1,6})|((:[0-9A-Fa-f]{1,4}){0,4}:((25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(\.(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}))|:))|(:(((:[0-9A-Fa-f]{1,4}){1,7})|((:[0-9A-Fa-f]{1,4}){0,5}:((25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(\.(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}))|:)))(%.+)?"#,
    ),
    (
        "IPV4",
        r#"(?:(?:[0-1]?[0-9]{1,2}|2[0-4][0-9]|25[0-5])[.](?:[0-1]?[0-9]{1,2}|2[0-4][0-9]|25[0-5])[.](?:[0-1]?[0-9]{1,2}|2[0-4][0-9]|25[0-5])[.](?:[0-1]?[0-9]{1,2}|2[0-4][0-9]|25[0-5]))"#,
    ),
    ("IP", r#"%{IPV6}|%{IPV4}"#),
    ("IPORHOST", r#"%{IP}|%{HOSTNAME}"#),
    ("HOSTPORT", r#"%{IPORHOST}:%{POSINT}"#),
    ("UNIXPATH", r#"(/([\w_%!$@:.,~-]+|\\.)*)+"#),
    ("TTY", r#"/dev/(pts|tty([pq])?)(\w+)?/?(?:[0-9]+)"#),
    ("WINPATH", r#"(?:[A-Za-z]+:|\\)(?:\\[^\\?*]*)+"#),
    ("PATH", r#"%{UNIXPATH}|%{WINPATH}"#),
    ("URIPROTO", r#"[A-Za-z]+(\+[A-Za-z+]+)?"#),
    ("URIHOST", r#"%{IPORHOST}(?::%{POSINT:port})?"#),
    ("URIPATH", r#"(?:/[A-Za-z0-9$.+!*'(){},~:;=@#%_\-]*)+"#),
    (
        "URIPARAM",
        r#"\?[A-Za-z0-9$.+!*'|(){},~@#%&/=:;_?\-\[\]<>]*"#,
    ),
    ("URIPATHPARAM", r#"%{URIPATH}(?:%{URIPARAM})?"#),
    (
        "URI",
        r#"%{URIPROTO}://(?:%{USER}(?::[^@]*)?@)?(?:%{URIHOST})?(?:%{URIPATHPARAM})?"#,
    ),
    (
        "MONTH",
        r#"\bJan(?:uary|uar)?|Feb(?:ruary|ruar)?|M(?:a|ä)?r(?:ch|z)?|Apr(?:il)?|Ma(?:y|i)?|Jun(?:e|i)?|Jul(?:y)?|Aug(?:ust)?|Sep(?:tember)?|O(?:c|k)?t(?:ober)?|Nov(?:ember)?|De(?:c|z)(?:ember)?\b"#,
    ),
    ("MONTHNUM", r#"0?[1-9]|1[0-2]"#),
    ("MONTHNUM2", r#"0[1-9]|1[0-2]"#),
    ("MONTHDAY", r#"(?:0[1-9])|(?:[12][0-9])|(?:3[01])|[1-9]"#),
    (
        "DAY",
        r#"Mon(?:day)?|Tue(?:sday)?|Wed(?:nesday)?|Thu(?:rsday)?|Fri(?:day)?|Sat(?:urday)?|Sun(?:day)?"#,
    ),
    ("YEAR", r#"(?:\d\d){1,2}"#),
    ("HOUR", r#"2[0123]|[01]?[0-9]"#),
    ("MINUTE", r#"[0-5][0-9]"#),
    ("SECOND", r#"(?:[0-5]?[0-9]|60)(?:[:.,][0-9]+)?"#),
    ("TIME", r#"%{HOUR}:%{MINUTE}:%{SECOND}"#),
    ("DATE_US", r#"%{MONTHNUM}[/-]%{MONTHDAY}[/-]%{YEAR}"#),
    ("DATE_EU", r#"%{MONTHDAY}[./-]%{MONTHNUM}[./-]%{YEAR}"#),
    ("DATE_X", r#"%{YEAR}/%{MONTHNUM2}/%{MONTHDAY}"#),
    ("ISO8601_TIMEZONE", r#"Z|[+-]%{HOUR}(?::?%{MINUTE})"#),
    ("ISO8601_SECOND", r#"%{SECOND}|60"#),
    ("DATESTAMP_ISO8601", r#"%{YEAR}-%{MONTHNUM}-%{MONTHDAY}"#),
    (
        "TIMESTAMP_ISO8601",
        r#"%{DATESTAMP_ISO8601}[T ]%{HOUR}:?%{MINUTE}(?::?%{SECOND})?%{ISO8601_TIMEZONE}?"#,
    ),
    ("DATE", r#"%{DATE_US}|%{DATE_EU}|%{DATE_X}"#),
    ("DATESTAMP", r#"%{DATE}[- ]%{TIME}"#),
    ("TZ", r#"[A-Z]{3}"#),
    ("NUMTZ", r#"[+-]\d{4}"#),
    (
        "DATESTAMP_RFC822",
        r#"%{DAY} %{MONTH} %{MONTHDAY} %{YEAR} %{TIME} %{TZ}"#,
    ),
    (
        "DATESTAMP_RFC2822",
        r#"%{DAY}, %{MONTHDAY} %{MONTH} %{YEAR} %{TIME} %{ISO8601_TIMEZONE}"#,
    ),
    (
        "DATESTAMP_OTHER",
        r#"%{DAY} %{MONTH} %{MONTHDAY} %{TIME} %{TZ} %{YEAR}"#,
    ),
    (
        "DATESTAMP_EVENTLOG",
        r#"%{YEAR}%{MONTHNUM2}%{MONTHDAY}%{HOUR}%{MINUTE}%{SECOND}"#,
    ),
    (
        "HTTPDERROR_DATE",
        r#"%{DAY} %{MONTH} %{MONTHDAY} %{TIME} %{YEAR}"#,
    ),
    ("ANSIC", r#"%{DAY} %{MONTH} [_123]\d %{TIME} %{YEAR}""#),
    (
        "UNIXDATE",
        r#"%{DAY} %{MONTH} [_123]\d %{TIME} %{TZ} %{YEAR}"#,
    ),
    (
        "RUBYDATE",
        r#"%{DAY} %{MONTH} [0-3]\d %{TIME} %{NUMTZ} %{YEAR}"#,
    ),
    ("RFC822Z", r#"[0-3]\d %{MONTH} %{YEAR} %{TIME} %{NUMTZ}"#),
    (
        "RFC850",
        r#"%{DAY}, [0-3]\d-%{MONTH}-%{YEAR} %{TIME} %{TZ}"#,
    ),
    (
        "RFC1123",
        r#"%{DAY}, [0-3]\d %{MONTH} %{YEAR} %{TIME} %{TZ}"#,
    ),
    (
        "RFC1123Z",
        r#"%{DAY}, [0-3]\d %{MONTH} %{YEAR} %{TIME} %{NUMTZ}"#,
    ),
    (
        "RFC3339",
        r#"%{YEAR}-[01]\d-[0-3]\dT%{TIME}%{ISO8601_TIMEZONE}"#,
    ),
    (
        "RFC3339NANO",
        r#"%{YEAR}-[01]\d-[0-3]\dT%{TIME}\.\d{9}%{ISO8601_TIMEZONE}"#,
    ),
    ("KITCHEN", r#"\d{1,2}:\d{2}(AM|PM|am|pm)"#),
    ("SYSLOGTIMESTAMP", r#"%{MONTH} +%{MONTHDAY} %{TIME}"#),
    ("PROG", r#"[\x21-\x5a\x5c\x5e-\x7e]+"#),
    ("SYSLOGPROG", r#"%{PROG:program}(?:\[%{POSINT:pid}\])?"#),
    ("SYSLOGHOST", r#"%{IPORHOST}"#),
    (
        "SYSLOGFACILITY",
        r#"<%{NONNEGINT:facility}.%{NONNEGINT:priority}>"#,
    ),
    ("HTTPDATE", r#"%{MONTHDAY}/%{MONTH}/%{YEAR}:%{TIME} %{INT}"#),
    ("QS", r#"%{QUOTEDSTRING}"#),
    (
        "LOGLEVEL",
        r#"[Aa]lert|ALERT|[Tt]race|TRACE|[Dd]ebug|DEBUG|[Nn]otice|NOTICE|[Ii]nfo|INFO|[Ww]arn?(?:ing)?|WARN?(?:ING)?|[Ee]rr?(?:or)?|ERR?(?:OR)?|[Cc]rit?(?:ical)?|CRIT?(?:ICAL)?|[Ff]atal|FATAL|[Ss]evere|SEVERE|EMERG(?:ENCY)?|[Ee]merg(?:ency)?"#,
    ),
    (
        "SYSLOGBASE",
        r#"%{SYSLOGTIMESTAMP:timestamp} (?:%{SYSLOGFACILITY} )?%{SYSLOGHOST:logsource} %{SYSLOGPROG}:"#,
    ),
    (
        "COMMONAPACHELOG",
        r#"%{IPORHOST:clientip} %{HTTPDUSER:ident} %{USER:auth} \[%{HTTPDATE:timestamp}\] "(?:%{WORD:verb} %{NOTSPACE:request}(?: HTTP/%{NUMBER:httpversion})?|%{DATA:rawrequest})" %{NUMBER:response} (?:%{NUMBER:bytes}|-)"#,
    ),
    (
        "COMBINEDAPACHELOG",
        r#"%{COMMONAPACHELOG} %{QS:referrer} %{QS:agent}"#,
    ),
    (
        "HTTPD20_ERRORLOG",
        r#"\[%{HTTPDERROR_DATE:timestamp}\] \[%{LOGLEVEL:loglevel}\] (?:\[client %{IPORHOST:clientip}\] ){0,1}%{GREEDYDATA:errormsg}"#,
    ),
    (
        "HTTPD24_ERRORLOG",
        r#"\[%{HTTPDERROR_DATE:timestamp}\] \[%{WORD:module}:%{LOGLEVEL:loglevel}\] \[pid %{POSINT:pid}:tid %{NUMBER:tid}\]( \(%{POSINT:proxy_errorcode}\)%{DATA:proxy_errormessage}:)?( \[client %{IPORHOST:client}:%{POSINT:clientport}\])? %{DATA:errorcode}: %{GREEDYDATA:message}"#,
    ),
    (
        "HTTPD_ERRORLOG",
        r#"%{HTTPD20_ERRORLOG}|%{HTTPD24_ERRORLOG}"#,
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_patterns_compile() {
        let host = Host::new_base();
        for (name, _) in BASE_PATTERNS {
            let p = host.compile(&format!("%{{{name}}}"));
            assert!(p.is_ok(), "{name}: {:?}", p.err());
        }
    }

    #[test]
    fn parse() {
        let mut host = Host::new_base();
        host.add_from_reader("ONE \\d\r\n\nnot a def line!\nTWO %{ONE:one}-%{ONE:two}")
            .expect("defs");
        let p = host.compile("%{ONE:zero}-%{TWO:three}").expect("pattern");
        let (keys, vals) = p.parse_key_values("0-1-2").expect("match");
        assert_eq!(keys, ["zero", "three", "one", "two"]);
        assert_eq!(vals, ["0", "1-2", "1", "2"]);
        assert!(p.parse_key_values("x").is_none());
        assert_eq!(host.add("ONE", "x"), Err(ERR_ALREADY_EXIST.to_string()));
        assert_eq!(host.add("", "x"), Err(ERR_EMPTY_NAME.to_string()));
        assert_eq!(host.add("X", ""), Err(ERR_EMPTY_EXPRESSION.to_string()));
        assert_eq!(
            host.add("X", "%{NOPE}"),
            Err("the 'NOPE' pattern doesn't exist".to_string())
        );
        assert_eq!(
            host.add("X", "("),
            Err("error parsing regexp: missing closing ): `(`".to_string())
        );
        assert_eq!(cap_count(r"(a)(?:b)(?i)\(c"), 1);
    }

    #[test]
    fn exponential_patterns() {
        // Each pattern doubles the previous one, so expanding the last
        // would take terabytes.
        let mut defs = String::from("P0 a\n");
        for i in 1..48 {
            defs.push_str(&format!("P{i} %{{P{}}}%{{P{}}}\n", i - 1, i - 1));
        }
        let mut host = Host::new_base();
        let err = host.add_from_reader(&defs).expect_err("too large");
        assert!(err.contains("expression too large"), "{err}");
    }
}
