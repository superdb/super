//! Regular expression functions (Go's `runtime/expr/function`
//! `regexp.go` and `grep.go`).  See [`superdb_regexp`].

use std::sync::Arc;

use superdb::Type;
use superdb_regexp::{Regex, SyntaxError};
use superdb_vector::{
    Any, Array, Bool, Combiner, Error as ErrorVec, Kind, StringVec, bool_value, combine, pick,
    string_value, under,
};

use super::string::wrapped_error;
use super::{Function, Spec, under_all};
use crate::context::Context;
use crate::expr::search::{RegexpMatcher, Search};
use crate::expr::{CATCH_ALL, Evaluator, This, catch, catch_first};

/// The function `name` if it's one of this module's.
pub(super) fn lookup(rctx: &Arc<Context>, name: &str) -> Option<Spec> {
    let rctx = rctx.clone();
    Some(match name {
        "grep" => Spec::new(Grep::new(rctx), 2, 2),
        "regexp" => Spec::new(RegexpFn::new(rctx), 2, 2),
        "regexp_replace" => Spec::new(RegexpReplace::new(rctx), 3, 3),
        _ => return None,
    })
}

/// Go's `regexpErrMsg`.
fn regexp_err_msg(name: &str, err: &SyntaxError) -> String {
    format!("{name}: invalid regular expression: {}", err.code)
}

/// The last expression compiled and the result (Go's `re`, `restr` and
/// `err` fields).  Unlike Go's, the cache starts empty, so an empty first
/// expression is compiled rather than leaving no expression.
#[derive(Default)]
struct Cache(Option<(String, Result<Regex, SyntaxError>)>);

impl Cache {
    fn get(&mut self, expr: &str) -> &Result<Regex, SyntaxError> {
        if self.0.as_ref().is_none_or(|(s, _)| s != expr) {
            self.0 = Some((expr.to_string(), superdb_regexp::compile(expr)));
        }
        &self.0.as_ref().expect("compiled").1
    }
}

/// Go's `Regexp`: the match of an expression and its groups.
///
/// Go's `Regexp` and `RegexpReplace` crash on an empty expression in the
/// first value they see (their cached expression starts empty and
/// uncompiled); here it matches the empty string.
pub struct RegexpFn {
    rctx: Arc<Context>,
    cache: Cache,
}

impl RegexpFn {
    fn new(rctx: Arc<Context>) -> RegexpFn {
        RegexpFn {
            rctx,
            cache: Cache::default(),
        }
    }
}

impl Function for RegexpFn {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "regexp") {
            return vec;
        }
        let args = under_all(args);
        let (reg_vec, input_vec) = (&args[0], &args[1]);
        if reg_vec.typ() != Type::STRING {
            return wrapped_error(&self.rctx, "regexp: string required for first arg", reg_vec);
        }
        if input_vec.typ() != Type::STRING {
            return wrapped_error(
                &self.rctx,
                "regexp: string required for second arg",
                input_vec,
            );
        }
        let mut err_msg = StringVec::new_empty(0);
        let mut errs = Vec::new();
        let mut inner = StringVec::new_empty(0);
        let mut offsets = vec![0];
        for i in 0..reg_vec.len() {
            let re = match self.cache.get(&string_value(reg_vec, i)) {
                Ok(re) => re,
                Err(err) => {
                    err_msg.append(&regexp_err_msg("regexp", err));
                    errs.push(i);
                    continue;
                }
            };
            let s = string_value(input_vec, i);
            for m in re.captures(&s).iter().flat_map(|c| c.iter()) {
                inner.append(m.map_or("", |m| m.as_str()));
            }
            offsets.push(inner.len());
        }
        let typ = sctx.lookup_type_array(&Type::STRING);
        let mut c = Combiner::new(Array::new(typ, offsets, inner.into()).into());
        if !errs.is_empty() {
            let picked = pick(reg_vec, &errs);
            c.add(
                errs,
                ErrorVec::new_vec_wrapped(sctx, err_msg.into(), picked).into(),
            );
        }
        c.result()
    }
}

/// Go's `RegexpReplace`.
pub struct RegexpReplace {
    rctx: Arc<Context>,
    cache: Cache,
}

impl RegexpReplace {
    fn new(rctx: Arc<Context>) -> RegexpReplace {
        RegexpReplace {
            rctx,
            cache: Cache::default(),
        }
    }
}

impl Function for RegexpReplace {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "regexp_replace") {
            return vec;
        }
        let args = under_all(args);
        for vec in &args {
            if vec.typ() != Type::STRING {
                return wrapped_error(&self.rctx, "regexp_replace: string arg required", vec);
            }
        }
        let (s_vec, re_vec, replace_vec) = (&args[0], &args[1], &args[2]);
        let mut err_msg = StringVec::new_empty(0);
        let mut errs = Vec::new();
        let mut out = StringVec::new_empty(0);
        for i in 0..s_vec.len() {
            let re = match self.cache.get(&string_value(re_vec, i)) {
                Ok(re) => re,
                Err(err) => {
                    err_msg.append(&regexp_err_msg("regexp_replace", err));
                    errs.push(i);
                    continue;
                }
            };
            let s = string_value(s_vec, i);
            out.append(&re.replace_all(&s, &*string_value(replace_vec, i)));
        }
        if errs.is_empty() {
            return out.into();
        }
        let picked = pick(re_vec, &errs);
        let err = ErrorVec::new_vec_wrapped(sctx, err_msg.into(), picked);
        combine(&out.into(), &errs, err.into())
    }
}

/// Go's `Grep`: whether a value contains a string that a regular
/// expression (normalized to NFC) matches.
pub struct Grep {
    rctx: Arc<Context>,
    /// The last pattern compiled and its search or error.
    cached: Option<(String, Result<Search, SyntaxError>)>,
}

impl Grep {
    fn new(rctx: Arc<Context>) -> Grep {
        Grep { rctx, cached: None }
    }

    /// Go's `compile`.
    fn compile(&mut self, pattern: &str) -> Result<&mut Search, SyntaxError> {
        if self.cached.as_ref().is_none_or(|(p, _)| p != pattern) {
            let nfc = superdb::nfc(pattern);
            let search = superdb_regexp::compile(&nfc).map(|re| {
                Search::new(&self.rctx.sctx, Box::new(RegexpMatcher(re)), Box::new(This))
            });
            self.cached = Some((pattern.to_string(), search));
        }
        match &mut self.cached.as_mut().expect("compiled").1 {
            Ok(search) => Ok(search),
            Err(err) => Err(err.clone()),
        }
    }
}

impl Function for Grep {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx.clone();
        let (pattern_vec, input_vec) = (&args[0], &args[1]);
        // A pattern of a named string type is a string (Go panics on one;
        // see port/DIVERGENCES.md).
        if pattern_vec.kind() == Kind::Error || pattern_vec.typ().under() != &Type::STRING {
            return wrapped_error(
                &self.rctx,
                "grep: pattern argument must be a string",
                pattern_vec,
            );
        }
        if input_vec.is_empty() {
            return Bool::new_false(0).into();
        }
        if let Some(vec) = catch(sctx, CATCH_ALL, pattern_vec, "grep") {
            return vec;
        }
        if let Some(vec) = catch(sctx, CATCH_ALL, input_vec, "grep") {
            return vec;
        }
        if let Any::Const(c) = under(pattern_vec) {
            let pattern = string_value(&c.any, 0).into_owned();
            return match self.compile(&pattern) {
                Ok(search) => search.eval(input_vec),
                Err(err) => wrapped_error(&self.rctx, &regexp_err_msg("grep", &err), pattern_vec),
            };
        }
        let mut err_msg = StringVec::new_empty(0);
        let mut errs = Vec::new();
        let mut matches = Vec::new();
        for i in 0..pattern_vec.len() {
            let pattern = string_value(under(pattern_vec), i).into_owned();
            match self.compile(&pattern) {
                Ok(search) => {
                    let v = search.eval(&pick(input_vec, &[i]));
                    if v.kind() == Kind::Bool && bool_value(&v, 0) {
                        matches.push(i - errs.len() as u32);
                    }
                }
                Err(err) => {
                    err_msg.append(&regexp_err_msg("grep", &err));
                    errs.push(i);
                }
            }
        }
        let mut out = Bool::new_false(pattern_vec.len() - errs.len() as u32);
        for k in matches {
            out.bits.set(k);
        }
        if errs.is_empty() {
            return out.into();
        }
        let mut c = Combiner::new(out.into());
        let picked = pick(pattern_vec, &errs);
        c.add(
            errs,
            ErrorVec::new_vec_wrapped(sctx, err_msg.into(), picked).into(),
        );
        c.result()
    }
}
