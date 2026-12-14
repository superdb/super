//! Searching values for strings (Go's `runtime/expr/search.go` and the
//! regular expression matcher of `matcher.go`).
//!
//! Only what the `grep` function uses is ported: [`Search`] with a
//! [`StringMatcher`], not Go's term search (`NewTermSearch`), and the
//! regular expression matcher without Go's literal fast paths, which
//! give the same results except for a literal with a surrogate escape,
//! which Go searches for as U+FFFD (a Go bug; see port/DIVERGENCES.md).

use superdb::Type;
use superdb_regexp::Regexp;
use superdb_vector::types::{TypeView, view};
use superdb_vector::{
    APPLY_RIP_OPTIONS, APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Bool, Kind, StringVec, or, pick,
    under, unwrap_view_or_const,
};

use super::logic::flatten_bool;
use super::{BoxEval, CATCH_ALL, CATCH_OPTION, apply_all, catch};

/// Tests strings of a flat string vector: all of them if `index` is
/// `None`, and otherwise only the strings at the slots in `index`, in that
/// order (Go's `StringMatcher`).  The result has one value for each
/// string tested.
pub trait StringMatcher: Send {
    #[allow(missing_docs)]
    fn match_strings(&self, vec: &StringVec, index: Option<&[u32]>) -> Bool;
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
pub struct Search {
    sctx: superdb::Context,
    m: Box<dyn StringMatcher>,
    e: BoxEval,
}

impl Search {
    /// Go's `NewSearch`: searches the values of `e` for strings that `m`
    /// matches.
    pub fn new(sctx: &superdb::Context, m: Box<dyn StringMatcher>, e: BoxEval) -> Search {
        Search {
            sctx: sctx.clone(),
            m,
            e,
        }
    }

    fn apply_eval(&self, vec: Any) -> Any {
        apply_all(
            APPLY_RIP_SUPERS | APPLY_RIP_UNIONS | APPLY_RIP_OPTIONS,
            |vecs| superdb_vector::stack::grow(|| self.eval_one(&vecs[0])),
            vec![vec],
        )
    }

    fn eval_one(&self, vec: &Any) -> Any {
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
    fn eval_for_list(&self, vec: &Any, offsets: &[u32], index: Option<&[u32]>, n: u32) -> Bool {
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
