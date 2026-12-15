//! rungen for search and pattern-matching expressions (Go's
//! `compileVamRegexpMatch`, `compileVamStringMatch`,
//! `compileVamRegexpSearch`, `compileVamSearch` and
//! `compileVamMatchExpr` in `compiler/rungen/vexpr.go`, with the type
//! assertions that a match expression's cases use).

use superdb::{Type, Value};
use superdb_dag as dag;
use superdb_regexp::{Regexp, SyntaxError};

use super::Builder;
use crate::error::{Error, Result};
use crate::expr::BoxEval;
use crate::expr::matchexpr::{Match, MatchCase};
use crate::expr::search::{
    ContainsFoldMatcher, LiteralMatcher, LiteralOp, RegexpMatcher, Search, StringMatch,
};

/// Go's `CompileRegexp` (in `runtime/sam/expr/boolean.go`): compiles
/// `pattern`, giving an error that quotes the whole pattern.
fn compile_regexp(pattern: &str) -> Result<Regexp> {
    Regexp::compile(pattern)
        .map_err(|err| Error::new(SyntaxError::new(err.code, pattern).to_string()))
}

impl Builder {
    /// Go's `compileVamRegexpMatch`.
    pub(super) fn compile_regexp_match(&mut self, e: &dag::RegexpMatchExpr) -> Result<BoxEval> {
        let operand = self.compile_expr_opt(&e.expr)?;
        let re = compile_regexp(&e.pattern)?;
        Ok(Box::new(StringMatch::new(
            self.sctx(),
            "regexp",
            Box::new(RegexpMatcher(re)),
            operand,
        )))
    }

    /// Go's `compileVamStringMatch`.
    pub(super) fn compile_string_match(&mut self, e: &dag::StringMatchExpr) -> Result<BoxEval> {
        let operand = self.compile_expr_opt(&e.expr)?;
        let op = match e.op.as_str() {
            "equal" => LiteralOp::Equal,
            "prefix" => LiteralOp::Prefix,
            "suffix" => LiteralOp::Suffix,
            "contains" => LiteralOp::Contains,
            op => {
                return Err(Error::new(format!("unknown string match operation {op:?}")));
            }
        };
        // StringMatchExpr comes from a RegexpMatchExpr, so it reports
        // errors the same way.
        Ok(Box::new(StringMatch::new(
            self.sctx(),
            "regexp",
            Box::new(LiteralMatcher::new(op, &e.literal)),
            operand,
        )))
    }

    /// Go's `compileVamRegexpSearch`.
    pub(super) fn compile_regexp_search(&mut self, e: &dag::RegexpSearchExpr) -> Result<BoxEval> {
        let operand = self.compile_expr_opt(&e.expr)?;
        let re = compile_regexp(&e.pattern)?;
        Ok(Box::new(Search::new(
            self.sctx(),
            Box::new(RegexpMatcher(re)),
            operand,
        )))
    }

    /// Go's `compileVamSearch`.
    pub(super) fn compile_search(&mut self, e: &dag::SearchExpr) -> Result<BoxEval> {
        let val = superdb::sup::parse_value(self.sctx(), &e.value)?;
        let operand = self.compile_expr_opt(&e.expr)?;
        if val.typ(self.sctx()).under() == &Type::STRING {
            // Do a grep-style substring search instead of an exact match
            // on each value.
            let term = superdb::nfc(under_string(&val));
            return Ok(Box::new(Search::new(
                self.sctx(),
                Box::new(ContainsFoldMatcher::new(&term)),
                operand,
            )));
        }
        Ok(Box::new(Search::new_term(
            &self.rctx, &e.text, val, operand,
        )))
    }

    /// Go's `compileVamMatchExpr`.
    pub(super) fn compile_match_expr(&mut self, e: &dag::MatchExpr) -> Result<BoxEval> {
        let operand = self.compile_expr_opt(&e.expr)?;
        let mut cases = Vec::new();
        for c in &e.cases {
            let typ = self.compile_expr_opt(&c.r#type)?;
            let input = self.compile_expr_opt(&c.input)?;
            let expr = self.compile_expr_opt(&c.expr)?;
            cases.push(MatchCase { typ, input, expr });
        }
        let r#else = match &e.r#else {
            Some(else_expr) => {
                let input = self.compile_expr_opt(&e.else_input)?;
                let expr = self.compile_expr(else_expr)?;
                Some((expr, input))
            }
            None => None,
        };
        Ok(Box::new(Match::new(&self.rctx, operand, cases, r#else)))
    }
}

/// The string of a string value, which may be of a named type.
fn under_string(val: &Value) -> &str {
    match val {
        Value::String(s) => s,
        Value::Named(_, v) => under_string(v),
        _ => unreachable!("value of a string type isn't a string"),
    }
}
