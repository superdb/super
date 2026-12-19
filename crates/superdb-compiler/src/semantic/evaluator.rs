//! Evaluating constant expressions at compile time.
//!
//! Go: `compiler/semantic/evaluator.go`.  The evaluator decides whether an
//! expression is constant, then generates its DAG and runs it with the
//! runtime (`rungen.EvalAtCompileTime`).

use std::collections::{BTreeMap, HashMap};

use superdb::{Context, Type, Value};

use super::Translator;
use super::resolver::FuncDef;
use super::sem::{self, Expr, Node, Op, Seq};

/// A value and its type, in the query's type context (Go's `super.Value`).
#[derive(Clone, Debug)]
pub struct Val {
    pub typ: Type,
    pub val: Value,
}

impl Val {
    pub fn new(sctx: &Context, val: Value) -> Val {
        let typ = val.try_typ(sctx).unwrap_or(Type::NULL);
        Val { typ, val }
    }

    fn under(&self) -> &Value {
        under_value(&self.val)
    }

    pub fn is_string(&self) -> bool {
        *self.typ.under() == Type::STRING && matches!(self.under(), Value::String(_))
    }

    pub fn as_string(&self) -> String {
        match self.under() {
            Value::String(s) => s.clone(),
            Value::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
            _ => String::new(),
        }
    }

    pub fn as_int(&self) -> i64 {
        match self.under() {
            Value::Int8(v) => *v as i64,
            Value::Int16(v) => *v as i64,
            Value::Int32(v) => *v as i64,
            Value::Int64(v) | Value::Duration(v) | Value::Timestamp(v) => *v,
            Value::Uint8(v) => *v as i64,
            Value::Uint16(v) => *v as i64,
            Value::Uint32(v) => *v as i64,
            Value::Uint64(v) => *v as i64,
            _ => 0,
        }
    }

    pub fn as_bool(&self) -> bool {
        matches!(self.under(), Value::Bool(true))
    }

    pub fn is_null(&self) -> bool {
        matches!(self.under(), Value::Null)
    }

    pub fn is_error(&self) -> bool {
        matches!(self.under(), Value::Error(_))
    }

    /// Go's `Value.Elements`: the elements of an array or set.
    pub fn elements(&self, sctx: &Context) -> Option<Vec<Val>> {
        match self.under() {
            Value::Array(_, elems) | Value::Set(_, elems) => {
                Some(elems.iter().map(|e| Val::new(sctx, e.clone())).collect())
            }
            _ => None,
        }
    }

    pub fn format(&self) -> String {
        superdb::sup::format_value_fused(&self.val)
    }
}

fn under_value(v: &Value) -> &Value {
    match v {
        Value::Named(_, v) | Value::Union(_, v) | Value::Super(_, v, _) => under_value(v),
        v => v,
    }
}

/// Go's `present`: val without wrappers, or None if it's absent.
fn present(v: &Value) -> Option<&Value> {
    match under_value(v) {
        Value::Option(_, None) | Value::Null | Value::Missing | Value::None => None,
        Value::Option(_, Some(v)) => present(v),
        v => Some(v),
    }
}

/// Go's `has_error` function on a value.
pub fn has_error(val: &Val) -> bool {
    fn has(v: &Value) -> bool {
        match v {
            Value::Error(_) => true,
            Value::Record(fields) => fields.iter().any(|(_, v)| has(v)),
            Value::Array(_, elems) | Value::Set(_, elems) => elems.iter().any(has),
            Value::Map(_, _, entries) => entries.iter().any(|(k, v)| has(k) || has(v)),
            Value::Named(_, v) | Value::Union(_, v) | Value::Super(_, v, _) => has(v),
            Value::Option(_, Some(v)) => has(v),
            _ => false,
        }
    }
    has(&val.val)
}

/// Go's `exec.HTTPMethod`.
pub fn http_method(val: &Val) -> Result<String, String> {
    match present(&val.val) {
        None => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err("method value must be a string".into()),
    }
}

/// Go's `exec.HTTPBody`.
pub fn http_body(val: &Val) -> Result<Option<Vec<u8>>, String> {
    match present(&val.val) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_bytes().to_vec())),
        Some(Value::Bytes(b)) => Ok(Some(b.clone())),
        Some(_) => Err("body value must be a string or bytes".into()),
    }
}

/// Go's `exec.HTTPHeaders`.
pub fn http_headers(val: &Val) -> Result<Option<BTreeMap<String, Vec<String>>>, String> {
    let Some(v) = present(&val.val) else {
        return Ok(None);
    };
    let Value::Record(fields) = v else {
        return Err("headers value must be a record".into());
    };
    let mut headers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, fv) in fields {
        let Some(fv) = present(fv) else {
            continue;
        };
        let strings = match fv {
            Value::Array(_, elems) | Value::Set(_, elems) => {
                let mut out = Vec::new();
                for e in elems {
                    match present(e) {
                        None => continue,
                        Some(Value::String(s)) => out.push(s.clone()),
                        Some(_) => {
                            return Err("array elements of header field must be strings".into());
                        }
                    }
                }
                out
            }
            Value::String(s) => vec![s.clone()],
            _ => {
                return Err(
                    "header field value must be a string or an array or set of strings".into(),
                );
            }
        };
        headers.entry(name.clone()).or_default().extend(strings);
    }
    Ok(Some(headers))
}

/// Errors collected while evaluating (Go's `errlist`).
type ErrLocs = Vec<(Node, String)>;

/// The constant analysis of Go's evaluator.
struct Evaluator<'a> {
    funcs: &'a BTreeMap<String, FuncDef>,
    materialized: &'a [super::MaterializedDef],
    seen: HashMap<String, bool>,
    errs: ErrLocs,
    const_this: bool,
    bad: bool,
    /// readData allows the expression to read data (as with the query of
    /// a type query declaration).
    read_data: bool,
}

impl Evaluator<'_> {
    fn seq(&mut self, seq: &Seq) -> bool {
        let save = self.const_this;
        for op in super::sem::flat(seq) {
            self.const_this = self.op(op);
        }
        let const_this = self.const_this;
        self.const_this = save;
        const_this
    }

    fn op(&mut self, op: &Op) -> bool {
        super::grow(|| self.op_inner(op))
    }

    fn op_inner(&mut self, op: &Op) -> bool {
        match op {
            Op::Shared(s) => {
                for op in super::sem::flat(&s.seq) {
                    self.const_this = self.op(op);
                }
                self.const_this
            }
            Op::FileScan(_)
            | Op::HTTPScan(_)
            | Op::TableScan(_)
            | Op::RobotScan(_)
            | Op::DBMetaScan(_)
            | Op::TableMetaScan(_)
            | Op::CommitMetaScan(_)
            | Op::DeleteScan(_) => {
                if !self.read_data {
                    self.errs
                        .push((op.node(), "cannot read data in constant expression".into()));
                }
                false
            }
            Op::MaterializedScan(o) => {
                let body = self.materialized[o.tag].body.clone();
                self.seq(&body)
            }
            Op::NullScan(_) => true,
            Op::Aggregate(o) => self.assignments(&o.keys) && self.assignments(&o.aggs),
            Op::Bad(_) => {
                self.bad = true;
                false
            }
            Op::Cut(o) => self.assignments(&o.args),
            Op::Debug(o) => self.expr(&o.expr) && self.const_this,
            Op::Distinct(o) => self.expr(&o.expr) && self.const_this,
            Op::Drop(o) => self.exprs(&o.args) && self.const_this,
            Op::Filter(o) => self.expr(&o.expr) && self.const_this,
            Op::Fork(o) => {
                let mut is_const = true;
                for seq in &o.paths {
                    if !self.seq(seq) {
                        is_const = false;
                    }
                }
                is_const
            }
            Op::Fuse(_) | Op::Head(_) | Op::Skip(_) | Op::Tail(_) | Op::Uniq(_) => self.const_this,
            Op::Join(o) => self.opt_expr(o.cond.as_ref()) && self.const_this,
            Op::Load(_) => true,
            Op::Merge(o) => self.sort_exprs(&o.exprs) && self.const_this,
            Op::Output(o) => {
                self.errs.push((
                    o.node,
                    "output operator cannot be used in a constant expression".into(),
                ));
                false
            }
            Op::Put(o) => self.assignments(&o.args) && self.const_this,
            Op::Rename(o) => self.assignments(&o.args) && self.const_this,
            Op::Sort(o) => self.sort_exprs(&o.exprs) && self.const_this,
            Op::Switch(o) => {
                self.const_this = self.opt_expr(o.expr.as_ref());
                let mut is_const = true;
                for c in &o.cases {
                    if !self.opt_expr(c.expr.as_ref()) {
                        is_const = false;
                    }
                    if !self.seq(&c.path) {
                        is_const = false;
                    }
                }
                is_const
            }
            Op::Top(o) => self.sort_exprs(&o.exprs) && self.const_this,
            Op::Unnest(o) => {
                self.const_this = self.expr(&o.expr);
                match &o.body {
                    Some(b) => self.seq(b),
                    None => self.seq(&Vec::new()),
                }
            }
            Op::Values(o) => self.exprs(&o.exprs),
            // Go panics on these, which its evaluator doesn't list.
            Op::Count(_) | Op::Infer(_) | Op::Pass(_) => self.const_this,
        }
    }

    fn assignments(&mut self, assignments: &[sem::Assignment]) -> bool {
        let mut is_const = true;
        for a in assignments {
            if !self.expr(&a.lhs) {
                is_const = false;
            }
            if !self.expr(&a.rhs) {
                is_const = false;
            }
        }
        is_const
    }

    fn sort_exprs(&mut self, exprs: &[sem::SortExpr]) -> bool {
        let mut is_const = true;
        for se in exprs {
            if !self.expr(&se.expr) {
                is_const = false;
            }
        }
        is_const
    }

    fn exprs(&mut self, exprs: &[Expr]) -> bool {
        let mut is_const = true;
        for e in exprs {
            if !self.expr(e) {
                is_const = false;
            }
        }
        is_const
    }

    fn opt_expr(&mut self, e: Option<&Expr>) -> bool {
        match e {
            None => true,
            Some(e) => self.expr(e),
        }
    }

    fn box_expr(&mut self, e: &Option<Box<Expr>>) -> bool {
        self.opt_expr(e.as_deref())
    }

    fn expr(&mut self, e: &Expr) -> bool {
        super::grow(|| self.expr_inner(e))
    }

    fn expr_inner(&mut self, e: &Expr) -> bool {
        match e {
            Expr::AggFunc(e) => {
                self.box_expr(&e.expr) && self.exprs(&e.params) && self.box_expr(&e.filter)
            }
            Expr::Array(e) => self.array_elems(&e.elems),
            Expr::Bad(_) => {
                self.bad = true;
                false
            }
            Expr::Binary(e) => self.expr(&e.lhs) && self.expr(&e.rhs),
            Expr::Call(e) => self.call(e),
            Expr::Cond(e) => self.expr(&e.cond) && self.expr(&e.then) && self.box_expr(&e.else_),
            Expr::Dot(e) => self.expr(&e.lhs),
            Expr::Index(e) => self.expr(&e.expr) && self.expr(&e.index),
            Expr::IsNull(e) => self.expr(&e.expr),
            Expr::TypeAssert(e) => self.expr(&e.expr) && self.expr(&e.typ),
            Expr::Match(e) => {
                let mut ok = self.expr(&e.expr);
                for c in &e.cases {
                    ok = self.expr(&c.typ) && self.expr(&c.input) && self.expr(&c.expr) && ok;
                }
                if e.else_.is_some() {
                    ok = self.box_expr(&e.else_input) && self.box_expr(&e.else_) && ok;
                }
                ok
            }
            Expr::MapCall(e) => self.expr(&e.expr) && self.call(&e.lambda),
            Expr::Map(e) => {
                let mut is_const = true;
                for entry in &e.entries {
                    if !self.expr(&entry.key) || !self.expr(&entry.value) {
                        is_const = false;
                    }
                }
                is_const
            }
            Expr::Primitive(_) | Expr::Type(_) => true,
            Expr::Record(e) => {
                let mut is_const = true;
                for elem in &e.elems {
                    let x = match elem {
                        sem::RecordElem::Field(f) => &f.value,
                        sem::RecordElem::Spread(s) => &s.expr,
                    };
                    if !self.expr(x) {
                        is_const = false;
                    }
                }
                is_const
            }
            Expr::RegexpMatch(e) => self.expr(&e.expr),
            Expr::RegexpSearch(e) => self.expr(&e.expr),
            Expr::SearchTerm(e) => self.expr(&e.expr),
            Expr::Set(e) => self.array_elems(&e.elems),
            Expr::Slice(e) => self.expr(&e.expr) && self.box_expr(&e.from) && self.box_expr(&e.to),
            Expr::Subquery(e) => self.seq(&e.body),
            Expr::This(_) => self.const_this,
            Expr::Unary(e) => self.expr(&e.operand),
            // Go panics on these (AggRef and FuncRef aren't listed).
            Expr::AggRef(_) | Expr::FuncRef(_) => true,
        }
    }

    fn call(&mut self, e: &sem::CallExpr) -> bool {
        if e.tag == "put" {
            // put changes a table so it's never evaluated at compile time.
            self.errs
                .push((e.node, "put cannot be used in a constant expression".into()));
            return false;
        }
        let is_const = self.exprs(&e.args);
        if let Some(f) = self.funcs.get(&e.tag)
            && !self.seen.get(&e.tag).copied().unwrap_or(false)
        {
            self.seen.insert(e.tag.clone(), true);
            let save = self.const_this;
            self.const_this = true;
            if let Some(body) = &f.body {
                let body = body.clone();
                self.expr(&body);
            }
            self.const_this = save;
        }
        is_const
    }

    fn array_elems(&mut self, elems: &[sem::ArrayElem]) -> bool {
        let mut is_const = true;
        for elem in elems {
            let x = match elem {
                sem::ArrayElem::Spread(s) => &s.expr,
                sem::ArrayElem::Expr(x) => &x.expr,
            };
            if !self.expr(x) {
                is_const = false;
            }
        }
        is_const
    }
}

impl Translator {
    /// mustEval leaves errors on the reporter and returns whether the eval
    /// was successful.
    pub fn must_eval(&mut self, e: &Expr) -> Option<Val> {
        self.must_eval_with(e, false)
    }

    /// mustEval of an evaluator whose readData is read_data.
    pub fn must_eval_with(&mut self, e: &Expr, read_data: bool) -> Option<Val> {
        let (val, errs, _, _) = self.eval(e, read_data, false);
        for (loc, err) in errs {
            self.error(loc, err);
        }
        if val.is_none() {
            self.must_eval_failed = true;
        }
        val
    }

    /// maybeEval leaves no errors behind and simply returns a value if the
    /// eval was successful.  But where the expression needs a part of the
    /// runtime that isn't ported, it reports that, since going on would
    /// make a different DAG than Go's.
    ///
    /// `per_value` says the expression is evaluated for each input value,
    /// so `this` is that value.  Go evaluates an expression that refers to
    /// `this` anyway, on an error value, and folds what it gets (a Go bug;
    /// see port/DIVERGENCES.md); here such an expression stays dynamic.
    /// Elsewhere (e.g. `from f"..."` with no input), `this` has no value,
    /// and Go's evaluation on an error value is the defined behavior.
    pub fn maybe_eval(&mut self, e: &Expr, per_value: bool) -> Option<Val> {
        let (val, errs, refused, is_const) = self.eval(e, false, per_value);
        if per_value && !is_const {
            return None;
        }
        if refused {
            for (loc, err) in errs {
                self.error(loc, err);
            }
        }
        val
    }

    /// Returns the value, the errors, whether the runtime refused the
    /// expression as needing a part of it that isn't ported, and whether
    /// it's constant.  With `stop_if_dynamic`, an expression that isn't
    /// constant isn't evaluated.
    fn eval(
        &mut self,
        e: &Expr,
        read_data: bool,
        stop_if_dynamic: bool,
    ) -> (Option<Val>, ErrLocs, bool, bool) {
        if let Expr::Primitive(lit) = e {
            return match superdb::sup::parse_value(&self.sctx, &lit.value) {
                Ok(v) => (Some(Val::new(&self.sctx, v)), Vec::new(), false, true),
                Err(err) => (None, vec![(lit.node, err.to_string())], false, true),
            };
        }
        let mut ev = Evaluator {
            funcs: &self.resolver.funcs,
            materialized: &self.materialized_defs,
            seen: HashMap::new(),
            errs: Vec::new(),
            const_this: false,
            bad: false,
            read_data,
        };
        let is_const = ev.expr(e);
        if !ev.errs.is_empty() || ev.bad {
            return (None, ev.errs, false, is_const);
        }
        if stop_if_dynamic && !is_const {
            return (None, Vec::new(), false, false);
        }
        let types = self.get_types();
        let main = super::dagen::Dagen::new(&mut self.reporter).assemble_expr(
            e,
            types,
            &self.resolver.funcs,
            &self.materialized_defs,
        );
        // Go passes its environment only to an expression that may read
        // data; any other is constant, which reads none.
        let env = match (read_data, &self.env.runtime) {
            (true, Some(env)) => env.0.clone(),
            _ => Default::default(),
        };
        match superdb_runtime::rungen::eval_at_compile_time(&self.sctx, env, &main) {
            Ok(v) => (Some(Val::new(&self.sctx, v)), Vec::new(), false, is_const),
            Err(err) if is_unsupported(&err) => {
                let n = e.node();
                let msg = err.message().to_string();
                // An expression with an error already reported needs no
                // word that its evaluation is refused.  One the checker
                // holds may yet be dropped, so the refusal waits to see.
                if self.reporter.has_error_within(n) {
                    (None, Vec::new(), false, is_const)
                } else if self.holds_error_within(n) {
                    self.pending_refusals.push((n, msg));
                    (None, Vec::new(), false, is_const)
                } else {
                    (None, vec![(n, msg)], true, is_const)
                }
            }
            Err(err) => (None, vec![(e.node(), err.to_string())], false, is_const),
        }
    }
}

/// Whether `err` says the runtime needs a part of Go's that isn't ported.
/// Going on without the value would make a different DAG than Go's, so
/// such an error is reported wherever the value matters, even where Go
/// would only try to evaluate the expression.
fn is_unsupported(err: &superdb_runtime::Error) -> bool {
    err.message()
        .starts_with(superdb_runtime::context::UNSUPPORTED_PREFIX)
}
