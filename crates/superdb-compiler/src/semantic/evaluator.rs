//! Evaluating constant expressions at compile time.
//!
//! Go: `compiler/semantic/evaluator.go`.  Go decides whether an expression
//! is constant here, then compiles it to a DAG and runs it with the
//! runtime (`rungen.EvalAtCompileTime`).  The runtime isn't ported yet (the
//! P1 session is building it), so [`Translator::maybe_eval`] runs a
//! minimal local interpreter over the sem tree instead: literals, record,
//! array, and set expressions, unary and binary operators, and a few
//! functions.  It evaluates only what it's sure gives the runtime's
//! result, and anything else is reported as an error naming this
//! limitation.  Replace [`Interp`] with the runtime once it lands.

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
        superdb::sup::format_value(&self.val)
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
    /// eval was successful.  But where the local interpreter can't evaluate
    /// an expression that the runtime would, it reports that, since going
    /// on would make a different DAG than Go's.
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

    /// Returns the value, the errors, whether the interpreter refused the
    /// expression, and whether it's constant.  With `stop_if_dynamic`, an
    /// expression that isn't constant isn't interpreted.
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
        let mut cx = Interp {
            sctx: &self.sctx,
            defs: &self.defs,
        };
        match cx.expr(e) {
            Ok(v) => (Some(Val::new(&self.sctx, v)), Vec::new(), false, is_const),
            Err(Unsupported(what)) => {
                let n = e.node();
                let msg = format!("compile-time evaluation of {what} {NEEDS_RUNTIME}");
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
        }
    }
}

/// The tail of the error for an expression the local interpreter can't
/// evaluate.
const NEEDS_RUNTIME: &str = "requires the runtime (not yet ported)";

/// An expression the local interpreter can't evaluate.
struct Unsupported(String);

/// The minimal local interpreter (see the module comment).
struct Interp<'a> {
    sctx: &'a Context,
    defs: &'a Context,
}

fn errorf(msg: &str) -> Value {
    Value::Error(Box::new(Value::String(msg.to_string())))
}

impl Interp<'_> {
    fn expr(&mut self, e: &Expr) -> Result<Value, Unsupported> {
        super::grow(|| self.expr_inner(e))
    }

    fn expr_inner(&mut self, e: &Expr) -> Result<Value, Unsupported> {
        Ok(match e {
            Expr::Primitive(p) => superdb::sup::parse_value(self.sctx, &p.value)
                .map_err(|_| Unsupported(format!("literal {}", p.value)))?,
            Expr::Type(t) => {
                let typ = self
                    .defs
                    .lookup_type(t.id)
                    .and_then(|t| self.sctx.translate_type(&t))
                    .map_err(|_| Unsupported("type".into()))?;
                Value::Type(typ)
            }
            // The runtime evaluates this on an error value and catches
            // the panic of a field access.
            Expr::This(_) => errorf("evalAtCompileTime"),
            Expr::Record(r) => {
                let mut fields: Vec<(String, Value)> = Vec::new();
                for elem in &r.elems {
                    match elem {
                        sem::RecordElem::Field(f) => {
                            let v = self.expr(&f.value)?;
                            if matches!(v, Value::None) {
                                continue;
                            }
                            if matches!(v, Value::Missing) {
                                // The runtime makes this an error.
                                return Err(Unsupported("a missing field".into()));
                            }
                            set_field(&mut fields, &f.name, v);
                        }
                        sem::RecordElem::Spread(s) => match &self.expr(&s.expr)? {
                            Value::Record(fs) => {
                                for (k, v) in fs {
                                    set_field(&mut fields, k, v.clone());
                                }
                            }
                            _ => return Err(Unsupported("spread of a non-record".into())),
                        },
                    }
                }
                Value::Record(fields)
            }
            Expr::Array(a) => {
                let elems = self.array_elems(&a.elems)?;
                let inner = self.elem_type(&elems)?;
                Value::Array(inner, elems)
            }
            Expr::Set(a) => {
                let elems = self.array_elems(&a.elems)?;
                let inner = self.elem_type(&elems)?;
                // The runtime sorts a set's elements by their encodings and
                // removes duplicates, as the SUP parser does, so the set is
                // normalized by a trip through SUP.
                let set = Value::Set(inner, elems);
                superdb::sup::parse_value(self.sctx, &superdb::sup::format_value(&set))
                    .map_err(|_| Unsupported("this expression".into()))?
            }
            Expr::Unary(u) => {
                let v = self.expr(&u.operand)?;
                if u.op == "-" && matches!(v, Value::Error(_)) {
                    return Ok(Value::Error(Box::new(Value::Record(vec![
                        (
                            "message".into(),
                            Value::String("unary '-': error value encountered".into()),
                        ),
                        ("on".into(), v),
                    ]))));
                }
                match (u.op.as_str(), v) {
                    // The runtime reports an underflow negating the least
                    // int64 or duration.
                    ("-", Value::Int64(i)) if i != i64::MIN => Value::Int64(-i),
                    ("-", Value::Float64(f)) => float(-f)?,
                    ("-", Value::Duration(d)) if d != i64::MIN => Value::Duration(-d),
                    ("!", Value::Bool(b)) => Value::Bool(!b),
                    ("!", Value::Null) => Value::Null,
                    (op, v) => {
                        return Err(Unsupported(format!(
                            "{op}{}",
                            superdb::sup::format_value(&v)
                        )));
                    }
                }
            }
            Expr::Binary(b) => {
                let l = self.expr(&b.lhs)?;
                let r = self.expr(&b.rhs)?;
                binary(&b.op, l, r)?
            }
            Expr::Call(c) => self.call(c)?,
            Expr::Cond(c) => {
                let cond = self.expr(&c.cond)?;
                match cond {
                    Value::Bool(true) => self.expr(&c.then)?,
                    Value::Bool(false) | Value::Null => match &c.else_ {
                        Some(e) => self.expr(e)?,
                        None => Value::Null,
                    },
                    _ => return Err(Unsupported("conditional on a non-boolean".into())),
                }
            }
            _ => return Err(Unsupported("this expression".into())),
        })
    }

    fn array_elems(&mut self, elems: &[sem::ArrayElem]) -> Result<Vec<Value>, Unsupported> {
        let mut out = Vec::new();
        for elem in elems {
            match elem {
                sem::ArrayElem::Expr(x) => {
                    let v = self.expr(&x.expr)?;
                    if matches!(v, Value::Missing) {
                        return Err(Unsupported("a missing element".into()));
                    }
                    if !matches!(v, Value::None) {
                        out.push(v);
                    }
                }
                sem::ArrayElem::Spread(_) => return Err(Unsupported("spread".into())),
            }
        }
        Ok(out)
    }

    /// The element type of an array or set of elems.  The runtime makes a
    /// union of mixed types and wraps the elements, which isn't done here.
    fn elem_type(&self, elems: &[Value]) -> Result<Type, Unsupported> {
        let mut types: Vec<Type> = Vec::new();
        for e in elems {
            let t = e.try_typ(self.sctx).unwrap_or(Type::NULL);
            if !types.contains(&t) {
                types.push(t);
            }
        }
        match types.len() {
            0 => Ok(Type::NULL),
            1 => Ok(types.pop().unwrap()),
            _ => Err(Unsupported("this expression".into())),
        }
    }

    fn call(&mut self, c: &sem::CallExpr) -> Result<Value, Unsupported> {
        let mut args = Vec::new();
        for a in &c.args {
            args.push(self.expr(a)?);
        }
        Ok(match (c.tag.as_str(), args.as_slice()) {
            ("concat", _) => {
                let mut s = String::new();
                for a in &args {
                    match a {
                        Value::String(x) => s.push_str(x),
                        Value::Null => {}
                        // The runtime returns the first error.
                        Value::Error(_) => return Ok(a.clone()),
                        _ => return Err(Unsupported("concat of a non-string".into())),
                    }
                }
                Value::String(s)
            }
            // Only the casts whose result is certain: the runtime formats
            // other values its own way, and keeps a cast of null.
            ("cast", [v, Value::Type(t)]) if *t == Type::STRING => match v {
                Value::String(s) => Value::String(s.clone()),
                // The runtime returns an error unchanged.
                Value::Error(_) => v.clone(),
                Value::Int64(i) => Value::String(i.to_string()),
                Value::Bool(b) => Value::String(b.to_string()),
                _ => return Err(Unsupported("function cast".into())),
            },
            // Go's case mappings differ from Rust's outside ASCII (final
            // sigma, ß, ligatures).
            ("lower", [Value::String(s)]) if s.is_ascii() => Value::String(s.to_ascii_lowercase()),
            ("upper", [Value::String(s)]) if s.is_ascii() => Value::String(s.to_ascii_uppercase()),
            ("len", [Value::String(s)]) => Value::Int64(s.chars().count() as i64),
            ("len", [Value::Array(_, e) | Value::Set(_, e)]) => Value::Int64(e.len() as i64),
            ("error", [v]) => Value::Error(Box::new(v.clone())),
            // No value of a named type gets here: a cast to one is refused,
            // and a literal can't name a type.
            ("is_error", [v]) => Value::Bool(matches!(v, Value::Error(_))),
            (tag, _) => return Err(Unsupported(format!("function {tag}"))),
        })
    }
}

fn set_field(fields: &mut Vec<(String, Value)>, name: &str, v: Value) {
    if let Some(f) = fields.iter_mut().find(|(k, _)| k == name) {
        f.1 = v;
    } else {
        fields.push((name.to_string(), v));
    }
}

fn binary(op: &str, l: Value, r: Value) -> Result<Value, Unsupported> {
    use Value::*;
    let unsupported = |l: &Value, r: &Value| {
        Unsupported(format!(
            "{} {op} {}",
            superdb::sup::format_value(l),
            superdb::sup::format_value(r)
        ))
    };
    // The runtime's three-valued logic with null and error operands isn't
    // modeled beyond what decides the result.
    if op == "and" {
        return match (&l, &r) {
            (Bool(false), _) | (_, Bool(false)) => Ok(Bool(false)),
            (Bool(true), Bool(true)) => Ok(Bool(true)),
            _ => Err(unsupported(&l, &r)),
        };
    }
    if op == "or" {
        return match (&l, &r) {
            (Bool(true), _) | (_, Bool(true)) => Ok(Bool(true)),
            (Bool(false), Bool(false)) => Ok(Bool(false)),
            _ => Err(unsupported(&l, &r)),
        };
    }
    if op == "??" {
        // Only null is coalesced: missing ?? 1 is missing.
        return match &l {
            Null => Ok(r),
            None => Err(unsupported(&l, &r)),
            _ => Ok(l),
        };
    }
    // An error operand is wrapped as the runtime does.
    if matches!(
        op,
        "+" | "-" | "*" | "/" | "%" | "==" | "!=" | "<" | "<=" | ">" | ">="
    ) {
        for v in [&l, &r] {
            if let Error(_) = v {
                return Ok(Error(Box::new(Record(vec![
                    (
                        "message".into(),
                        String(format!("{op}: error value encountered")),
                    ),
                    ("on".into(), v.clone()),
                ]))));
            }
        }
    }
    if matches!(op, "==" | "!=" | "<" | "<=" | ">" | ">=") {
        if matches!(l, Null) || matches!(r, Null) {
            return Ok(Null);
        }
        // The runtime compares numbers of different types by value, floats
        // as IEEE does (NaN), and so on, so only values compared exactly
        // here are.
        if !exactly_comparable(&l) || !exactly_comparable(&r) {
            return Err(unsupported(&l, &r));
        }
    }
    Ok(match (op, &l, &r) {
        ("+", Int64(a), Int64(b)) => Int64(a.wrapping_add(*b)),
        ("-", Int64(a), Int64(b)) => Int64(a.wrapping_sub(*b)),
        ("*", Int64(a), Int64(b)) => Int64(a.wrapping_mul(*b)),
        ("/", Int64(_), Int64(0)) | ("%", Int64(_), Int64(0)) => errorf("divide by zero"),
        ("/", Int64(a), Int64(b)) => Int64(a.wrapping_div(*b)),
        ("%", Int64(a), Int64(b)) => Int64(a.wrapping_rem(*b)),
        ("+", Float64(a), Float64(b)) => float(a + b)?,
        ("-", Float64(a), Float64(b)) => float(a - b)?,
        ("*", Float64(a), Float64(b)) => float(a * b)?,
        ("/", Float64(a), Float64(b)) => float(a / b)?,
        // Strings don't add: the checker reports a type mismatch, so the
        // runtime's error value never reaches a DAG, but it isn't a
        // string, so an index of it isn't constant.
        ("+", String(_), String(_)) => errorf("type mismatch"),
        ("==", a, b) if std::mem::discriminant(a) == std::mem::discriminant(b) => Bool(a == b),
        ("!=", a, b) if std::mem::discriminant(a) == std::mem::discriminant(b) => Bool(a != b),
        ("<", Int64(a), Int64(b)) => Bool(a < b),
        ("<=", Int64(a), Int64(b)) => Bool(a <= b),
        (">", Int64(a), Int64(b)) => Bool(a > b),
        (">=", Int64(a), Int64(b)) => Bool(a >= b),
        _ => return Err(unsupported(&l, &r)),
    })
}

/// Whether the runtime compares `v` as `Value`'s `==` does: an int64,
/// string, bool or type, or a record, array or set of them.
fn exactly_comparable(v: &Value) -> bool {
    super::grow(|| match v {
        Value::Int64(_) | Value::String(_) | Value::Bool(_) | Value::Type(_) => true,
        Value::Record(fs) => fs.iter().all(|(_, v)| exactly_comparable(v)),
        Value::Array(_, es) | Value::Set(_, es) => es.iter().all(exactly_comparable),
        _ => false,
    })
}

/// A float result, unless it's one whose formatting may differ from the
/// runtime's (NaN, negative zero).
fn float(f: f64) -> Result<Value, Unsupported> {
    if f.is_nan() || (f == 0.0 && f.is_sign_negative()) {
        return Err(Unsupported(format!("float {f}")));
    }
    Ok(Value::Float64(f))
}
