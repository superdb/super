//! Generating the DAG from the sem tree.
//!
//! Go: `compiler/semantic/dagen.go`.

use std::collections::{BTreeMap, HashSet};

use superdb_dag as dag;
use superdb_dag::{Expr as DExpr, Op as DOp, Seq as DSeq, Uuid};

use super::sem::{self, Expr, Node, Op, Seq};
use super::{FuncDef, MaterializedDef, Reporter, is_unknown};

pub(super) struct Dagen<'a> {
    reporter: &'a mut Reporter,
    /// The node of each output operator, by its order of generation, for
    /// errors (Go's `outputs` map).
    outputs: Vec<Node>,
    /// The tables the query writes rows into, or `None` for a constant
    /// expression, which can't scan a table (see [`sem::SemiJoinExpr`]).
    written_tables: Option<&'a HashSet<Uuid>>,
    /// Whether there was a bad op, which has no DAG.
    bad: bool,
}

/// A DAG output operator's index into `Dagen::outputs` is carried in its
/// name while the DAG is being built, since dag types can't hold it.
const OUTPUT_MARK: char = '\u{0}';

impl<'a> Dagen<'a> {
    pub fn new(reporter: &'a mut Reporter, written_tables: Option<&'a HashSet<Uuid>>) -> Dagen<'a> {
        Dagen {
            reporter,
            outputs: Vec::new(),
            written_tables,
            bad: false,
        }
    }

    fn error(&mut self, n: Node, msg: &str) {
        self.reporter.error(n, msg);
    }

    pub fn assemble(
        &mut self,
        seq: &Seq,
        types: Vec<u8>,
        funcs: &BTreeMap<String, FuncDef>,
        m: &[MaterializedDef],
    ) -> dag::Main {
        let dag_seq = self.seq(seq);
        let mut dag_seq = self.check_outputs(true, true, dag_seq);
        let mut dag_funcs: Vec<dag::FuncDef> = funcs.values().map(|f| self.func(f)).collect();
        // Sort function entries so they are consistently ordered by
        // integer tag strings (compared as strings, as Go does).
        dag_funcs.sort_by(|a, b| a.tag.cmp(&b.tag));
        let materialized_defs = self.materialized_defs(m);
        self.unmark_seq(&mut dag_seq);
        self.unmark_funcs(&mut dag_funcs);
        assert!(!self.bad, "bad op in dagen");
        let mut materialized_defs = materialized_defs;
        for d in &mut materialized_defs {
            self.unmark_seq(&mut d.body);
        }
        dag::Main {
            types: dag::TypeDefs(types),
            funcs: dag_funcs,
            materialized_defs,
            body: dag_seq,
            ref_commits: Vec::new(),
        }
    }

    /// Go's `assembleExpr`, which Go's evaluator uses to run a constant
    /// expression with the runtime.  It's `None` if the expression, or a
    /// materialized query or function, has a bad op.
    pub fn assemble_expr(
        &mut self,
        e: &Expr,
        types: Vec<u8>,
        funcs: &BTreeMap<String, FuncDef>,
        m: &[MaterializedDef],
    ) -> Option<dag::MainExpr> {
        let expr = self.expr(e);
        let mut dag_funcs: Vec<dag::FuncDef> = funcs.values().map(|f| self.func(f)).collect();
        self.unmark_funcs(&mut dag_funcs);
        let mut materialized_defs = self.materialized_defs(m);
        if self.bad {
            return None;
        }
        for d in &mut materialized_defs {
            self.unmark_seq(&mut d.body);
        }
        let mut expr = Some(expr);
        self.unmark_expr_opt(&mut expr);
        Some(dag::MainExpr {
            types: dag::TypeDefs(types),
            funcs: dag_funcs,
            materialized_defs,
            expr,
        })
    }

    fn materialized_defs(&mut self, materialized: &[MaterializedDef]) -> Vec<dag::MaterializedDef> {
        materialized
            .iter()
            .map(|m| {
                let body = self.seq(&m.body);
                dag::MaterializedDef {
                    name: m.name.clone(),
                    body: self.check_outputs(true, false, body),
                }
            })
            .collect()
    }

    fn seq(&mut self, seq: &Seq) -> DSeq {
        sem::flat(seq).into_iter().map(|op| self.op(op)).collect()
    }

    fn op(&mut self, op: &Op) -> DOp {
        super::grow(|| self.op_inner(op))
    }

    fn op_inner(&mut self, op: &Op) -> DOp {
        match op {
            // Only seq calls op, and it splices shared ops.
            Op::Shared(_) => unreachable!("shared op in dagen"),
            Op::CommitMetaScan(op) => dag::CommitMetaScan {
                table: op.table,
                commit: op.commit,
                meta: op.meta.clone(),
                tap: op.tap,
                key_pruner: None,
            }
            .into(),
            Op::DBMetaScan(op) => dag::DBMetaScan {
                meta: op.meta.clone(),
            }
            .into(),
            Op::DeleteScan(op) => dag::DeleteScan {
                id: op.id,
                commit: op.commit,
            }
            .into(),
            Op::FileScan(op) => {
                let typ = match &op.typ {
                    Some(t) if !is_unknown(t) => superdb::sup::format_type(t),
                    _ => String::new(),
                };
                dag::FileScan {
                    paths: op.paths.clone(),
                    formats: op.formats.clone(),
                    delim: op.delim.clone(),
                    pushdown: empty_pushdown(),
                    r#type: typ,
                }
                .into()
            }
            Op::HTTPScan(op) => {
                let typ = match &op.typ {
                    Some(t) if !is_unknown(t) => superdb::sup::format_type(t),
                    _ => String::new(),
                };
                dag::HTTPScan {
                    url: op.url.clone(),
                    format: op.format.clone(),
                    delim: op.delim.clone(),
                    method: op.method.clone(),
                    headers: op.headers.clone(),
                    body: op.body.clone(),
                    r#type: typ,
                }
                .into()
            }
            Op::MaterializedScan(op) => dag::MaterializedScan { tag: op.tag as i64 }.into(),
            Op::NullScan(_) => dag::NullScan {}.into(),
            Op::RobotScan(op) => dag::RobotScan {
                expr: Some(self.expr(&op.expr)),
                format: op.format.clone(),
                delim: op.delim.clone(),
                filter: None,
                method: self.expr_opt(op.method.as_ref()),
                headers: self.expr_opt(op.headers.as_ref()),
                body: self.expr_opt(op.body.as_ref()),
            }
            .into(),
            Op::TableMetaScan(op) => dag::TableMetaScan {
                id: op.id,
                meta: op.meta.clone(),
            }
            .into(),
            Op::TableScan(op) => {
                let typ = match &op.typ {
                    Some(t) if !is_unknown(t) => superdb::sup::format_type(t),
                    _ => String::new(),
                };
                dag::TableScan {
                    id: op.id,
                    commit: op.commit,
                    r#type: typ,
                }
                .into()
            }
            Op::Aggregate(op) => dag::AggregateOp {
                limit: op.limit,
                keys: self.assignments(&op.keys),
                aggs: self.agg_assignments(&op.aggs),
                partials_in: false,
                partials_out: false,
            }
            .into(),
            Op::Bad(_) => {
                self.bad = true;
                dag::PassOp {}.into()
            }
            Op::Count(op) => dag::CountOp {
                alias: op.alias.clone(),
                expr: op.expr.as_ref().map(|e| self.expr(e)),
            }
            .into(),
            Op::Cut(op) => {
                let rec = new_record_expr_from_assignments(self.assignments(&op.args))
                    .unwrap_or_else(|e| panic!("{e}"));
                dag::ValuesOp { exprs: vec![rec] }.into()
            }
            Op::Debug(op) => dag::DebugOp {
                expr: Some(self.expr(&op.expr)),
                filter: self.expr_opt(op.filter.as_ref()),
            }
            .into(),
            Op::Distinct(op) => dag::DistinctOp {
                expr: Some(self.expr(&op.expr)),
                tuple: op.tuple,
            }
            .into(),
            Op::Drop(op) => dag::DropOp {
                args: self.exprs(&op.args),
            }
            .into(),
            Op::Filter(op) => dag::FilterOp {
                expr: Some(self.expr(&op.expr)),
            }
            .into(),
            Op::Fork(op) => dag::ForkOp {
                paths: self.paths(&op.paths),
            }
            .into(),
            Op::Fuse(op) => dag::FuseOp {
                complete: op.complete,
            }
            .into(),
            Op::Head(op) => dag::HeadOp { count: op.count }.into(),
            Op::Infer(op) => dag::InferOp { limit: op.limit }.into(),
            Op::Join(op) => dag::JoinOp {
                style: op.style.clone(),
                left_alias: op.left_alias.clone(),
                right_alias: op.right_alias.clone(),
                cond: self.expr_opt(op.cond.as_ref()),
            }
            .into(),
            Op::Load(op) => dag::LoadOp {
                table: op.table,
                branch: op.branch.clone(),
                author: op.author.clone(),
                message: op.message.clone(),
                meta: op.meta.clone(),
            }
            .into(),
            Op::Merge(op) => {
                if op.exprs.is_empty() {
                    return dag::CombineOp {}.into();
                }
                dag::MergeOp {
                    exprs: self.sort_exprs(&op.exprs),
                }
                .into()
            }
            Op::Output(op) => {
                self.outputs.push(op.node);
                let mark = format!("{OUTPUT_MARK}{}{OUTPUT_MARK}", self.outputs.len() - 1);
                dag::OutputOp {
                    name: format!("{mark}{}", op.name),
                }
                .into()
            }
            Op::Pass(_) => dag::PassOp {}.into(),
            Op::Put(op) => dag::PutOp {
                args: self.assignments(&op.args),
            }
            .into(),
            Op::Rename(op) => dag::RenameOp {
                args: self.assignments(&op.args),
            }
            .into(),
            Op::Skip(op) => dag::SkipOp { count: op.count }.into(),
            Op::Sort(op) => dag::SortOp {
                exprs: self.sort_exprs(&op.exprs),
                reverse: op.reverse,
            }
            .into(),
            Op::Switch(op) => dag::SwitchOp {
                expr: self.expr_opt(op.expr.as_ref()),
                cases: op
                    .cases
                    .iter()
                    .map(|c| dag::Case {
                        expr: self.expr_opt(c.expr.as_ref()),
                        path: self.seq(&c.path),
                    })
                    .collect(),
            }
            .into(),
            Op::Tail(op) => dag::TailOp { count: op.count }.into(),
            Op::Top(op) => dag::TopOp {
                limit: op.limit,
                exprs: self.sort_exprs(&op.exprs),
                reverse: op.reverse,
            }
            .into(),
            Op::Uniq(op) => dag::UniqOp { cflag: op.cflag }.into(),
            Op::Unnest(op) => self.unnest(op),
            Op::Values(op) => dag::ValuesOp {
                exprs: self.exprs(&op.exprs),
            }
            .into(),
        }
    }

    fn unnest(&mut self, op: &sem::UnnestOp) -> DOp {
        let u: DOp = dag::UnnestOp {
            expr: Some(self.expr(&op.expr)),
            field: op.field.clone(),
        }
        .into();
        let Some(body) = &op.body else {
            return u;
        };
        let body = self.seq(body);
        let mut body = self.check_outputs(true, false, body);
        body.insert(0, u);
        let body = collect_this(body);
        let s = dag::SubqueryExpr {
            materialized: false,
            sql: false,
            body,
        };
        dag::UnnestOp {
            expr: Some(s.into()),
            field: String::new(),
        }
        .into()
    }

    fn paths(&mut self, paths: &[Seq]) -> Vec<DSeq> {
        paths.iter().map(|p| self.seq(p)).collect()
    }

    fn assignments(&mut self, assignments: &[sem::Assignment]) -> Vec<dag::Assignment> {
        assignments
            .iter()
            .map(|a| dag::Assignment {
                lhs: Some(self.expr(&a.lhs)),
                rhs: Some(self.expr(&a.rhs)),
            })
            .collect()
    }

    fn agg_assignments(&mut self, assignments: &[sem::Assignment]) -> Vec<dag::Assignment> {
        assignments
            .iter()
            .map(|a| dag::Assignment {
                lhs: Some(self.expr(&a.lhs)),
                rhs: Some(self.agg_expr(&a.rhs)),
            })
            .collect()
    }

    fn agg_expr(&mut self, e: &Expr) -> DExpr {
        let Expr::AggFunc(agg) = e else {
            return dag::BadExpr {}.into();
        };
        dag::AggExpr {
            name: agg.name.clone(),
            distinct: agg.distinct,
            expr: self.expr_opt(agg.expr.as_deref()),
            params: self.exprs(&agg.params),
            filter: self.expr_opt(agg.filter.as_deref()),
        }
        .into()
    }

    fn sort_exprs(&mut self, exprs: &[sem::SortExpr]) -> Vec<dag::SortExpr> {
        exprs
            .iter()
            .map(|e| dag::SortExpr {
                key: Some(self.expr(&e.expr)),
                order: e.order,
                nulls: e.nulls,
            })
            .collect()
    }

    fn exprs(&mut self, exprs: &[Expr]) -> Vec<DExpr> {
        exprs.iter().map(|e| self.expr(e)).collect()
    }

    fn expr_opt(&mut self, e: Option<&Expr>) -> Option<DExpr> {
        e.map(|e| self.expr(e))
    }

    pub fn expr(&mut self, e: &Expr) -> DExpr {
        super::grow(|| self.expr_inner(e))
    }

    fn expr_inner(&mut self, e: &Expr) -> DExpr {
        match e {
            Expr::AggFunc(e) => {
                self.error(
                    e.node,
                    "call to aggregate function in non-aggregate context",
                );
                dag::BadExpr {}.into()
            }
            Expr::Bad(_) => dag::BadExpr {}.into(),
            Expr::Array(e) => dag::ArrayExpr {
                elems: self.array_elems(&e.elems),
            }
            .into(),
            Expr::Binary(e) => dag::BinaryExpr {
                op: e.op.clone(),
                lhs: Some(self.expr(&e.lhs)),
                rhs: Some(self.expr(&e.rhs)),
            }
            .into(),
            Expr::Call(e) => self.call(e).into(),
            Expr::SemiJoin(e) => match self.written_tables {
                Some(written) if !written.contains(&e.table) => dag::SemiJoinExpr {
                    table: e.table,
                    r#ref: Some(self.expr(&e.ref_)),
                    pred: Some(self.expr(&e.pred)),
                    join: Some(self.expr(&e.join)),
                }
                .into(),
                _ => self.expr(&e.pred),
            },
            Expr::Cond(e) => dag::CondExpr {
                cond: Some(self.expr(&e.cond)),
                then: Some(self.expr(&e.then)),
                r#else: self.expr_opt(e.else_.as_deref()),
            }
            .into(),
            Expr::Dot(e) => dag::DotExpr {
                lhs: Some(self.expr(&e.lhs)),
                rhs: e.rhs.clone(),
                noneish: e.noneish,
                nullish: e.nullish,
            }
            .into(),
            Expr::Index(e) => dag::IndexExpr {
                expr: Some(self.expr(&e.expr)),
                index: Some(self.expr(&e.index)),
                base1: e.base1,
            }
            .into(),
            Expr::IsNull(e) => dag::IsNullExpr {
                expr: Some(self.expr(&e.expr)),
            }
            .into(),
            Expr::TypeAssert(e) => dag::TypeAssertExpr {
                expr: Some(self.expr(&e.expr)),
                r#type: Some(self.expr(&e.typ)),
            }
            .into(),
            Expr::Match(e) => {
                let cases = e
                    .cases
                    .iter()
                    .map(|c| dag::MatchCase {
                        r#type: Some(self.expr(&c.typ)),
                        input: Some(self.expr(&c.input)),
                        expr: Some(self.expr(&c.expr)),
                    })
                    .collect();
                dag::MatchExpr {
                    expr: Some(self.expr(&e.expr)),
                    cases,
                    r#else: self.expr_opt(e.else_.as_deref()),
                    else_input: self.expr_opt(e.else_input.as_deref()),
                }
                .into()
            }
            Expr::Primitive(e) => dag::PrimitiveExpr {
                value: e.value.clone(),
            }
            .into(),
            Expr::MapCall(e) => dag::MapCallExpr {
                expr: Some(self.expr(&e.expr)),
                lambda: Some(self.call(&e.lambda)),
            }
            .into(),
            Expr::Map(e) => dag::MapExpr {
                entries: e
                    .entries
                    .iter()
                    .map(|en| dag::Entry {
                        key: Some(self.expr(&en.key)),
                        value: Some(self.expr(&en.value)),
                    })
                    .collect(),
            }
            .into(),
            Expr::Record(e) => dag::RecordExpr {
                elems: self.record_elems(&e.elems),
            }
            .into(),
            Expr::RegexpMatch(e) => dag::RegexpMatchExpr {
                pattern: e.pattern.clone(),
                expr: Some(self.expr(&e.expr)),
            }
            .into(),
            Expr::RegexpSearch(e) => dag::RegexpSearchExpr {
                pattern: e.pattern.clone(),
                expr: Some(self.expr(&e.expr)),
            }
            .into(),
            Expr::SearchTerm(e) => dag::SearchExpr {
                text: e.text.clone(),
                value: e.value.clone(),
                expr: Some(self.expr(&e.expr)),
            }
            .into(),
            Expr::Set(e) => dag::SetExpr {
                elems: self.array_elems(&e.elems),
            }
            .into(),
            Expr::Slice(e) => dag::SliceExpr {
                expr: Some(self.expr(&e.expr)),
                from: self.expr_opt(e.from.as_deref()),
                to: self.expr_opt(e.to.as_deref()),
                base1: e.base1,
            }
            .into(),
            Expr::Subquery(e) => self.subquery(e).into(),
            Expr::This(e) => dag::ThisExpr {
                chain: e.chain.clone(),
            }
            .into(),
            Expr::Type(e) => dag::TypeExpr { id: e.id as i64 }.into(),
            Expr::Unary(e) => dag::UnaryExpr {
                op: e.op.clone(),
                operand: Some(self.expr(&e.operand)),
            }
            .into(),
            // Go panics on a function reference used as a value (see
            // port/DIVERGENCES.md).
            Expr::FuncRef(f) => {
                self.error(f.node, "function reference used as a value");
                dag::BadExpr {}.into()
            }
            // Go panics on this; it can't appear in a DAG.
            Expr::AggRef(_) => panic!("dagen: unexpected {e:?}"),
        }
    }

    fn array_elems(&mut self, elems: &[sem::ArrayElem]) -> Vec<dag::VectorElem> {
        elems
            .iter()
            .map(|elem| match elem {
                sem::ArrayElem::Spread(s) => self.spread(&s.expr).into(),
                sem::ArrayElem::Expr(e) => dag::VectorValue {
                    expr: Some(self.expr(&e.expr)),
                }
                .into(),
            })
            .collect()
    }

    fn record_elems(&mut self, elems: &[sem::RecordElem]) -> Vec<dag::RecordElem> {
        elems
            .iter()
            .map(|elem| match elem {
                sem::RecordElem::Spread(s) => self.spread(&s.expr).into(),
                sem::RecordElem::Field(f) => dag::Field {
                    name: f.name.clone(),
                    value: Some(self.expr(&f.value)),
                }
                .into(),
            })
            .collect()
    }

    fn spread(&mut self, e: &Expr) -> dag::Spread {
        dag::Spread {
            expr: Some(self.expr(e)),
        }
    }

    fn subquery(&mut self, e: &sem::SubqueryExpr) -> dag::SubqueryExpr {
        let body = self.seq(&e.body);
        let mut body = self.check_outputs(true, false, body);
        if e.array {
            body = collect_this(body);
        }
        dag::SubqueryExpr {
            materialized: e.materialized,
            sql: e.sql,
            body,
        }
    }

    fn call(&mut self, c: &sem::CallExpr) -> dag::CallExpr {
        dag::CallExpr {
            tag: c.tag.clone(),
            args: self.exprs(&c.args),
        }
    }

    fn func(&mut self, f: &FuncDef) -> dag::FuncDef {
        dag::FuncDef {
            tag: f.tag.clone(),
            name: f.name.clone(),
            params: f.params.clone(),
            expr: f.body.as_ref().map(|b| self.expr(b)),
        }
    }

    /// Reports an error for any output operator of seq that isn't located
    /// in a leaf and, if `add_main` is true, adds an output operator for the
    /// main output to any leaf without one.
    fn check_outputs(&mut self, is_leaf: bool, add_main: bool, seq: DSeq) -> DSeq {
        super::grow(|| self.check_outputs_inner(is_leaf, add_main, seq))
    }

    fn check_outputs_inner(&mut self, is_leaf: bool, add_main: bool, mut seq: DSeq) -> DSeq {
        if seq.is_empty() {
            return seq;
        }
        let last_n = seq.len() - 1;
        #[allow(clippy::needless_range_loop)]
        for i in 0..seq.len() {
            let is_last = last_n == i;
            match &mut seq[i] {
                DOp::OutputOp(o) => {
                    if !is_last || !is_leaf {
                        let k = output_index(&o.name).expect("output mark");
                        let n = self.outputs[k];
                        self.error(n, "output operator must be a flowgraph leaf");
                    }
                }
                DOp::ScatterOp(o) => {
                    for p in o.paths.iter_mut() {
                        *p = self.check_outputs(is_last && is_leaf, add_main, std::mem::take(p));
                    }
                }
                DOp::ForkOp(o) => {
                    for p in o.paths.iter_mut() {
                        *p = self.check_outputs(is_last && is_leaf, add_main, std::mem::take(p));
                    }
                }
                DOp::SwitchOp(o) => {
                    for c in o.cases.iter_mut() {
                        c.path = self.check_outputs(
                            is_last && is_leaf,
                            add_main,
                            std::mem::take(&mut c.path),
                        );
                    }
                }
                _ => {}
            }
        }
        match &seq[last_n] {
            DOp::ForkOp(_) | DOp::OutputOp(_) | DOp::ScatterOp(_) | DOp::SwitchOp(_) => {}
            _ => {
                if is_leaf && add_main {
                    seq.push(
                        dag::OutputOp {
                            name: "main".into(),
                        }
                        .into(),
                    );
                }
            }
        }
        seq
    }

    // The marks on output names are removed once the outputs are checked.

    /// Unmarks the output operators in the subqueries of function
    /// bodies, which Go doesn't check (see `check_outputs`).
    fn unmark_funcs(&self, funcs: &mut [dag::FuncDef]) {
        for f in funcs {
            self.unmark_expr_opt(&mut f.expr);
        }
    }

    fn unmark_seq(&self, seq: &mut DSeq) {
        for op in seq.iter_mut() {
            self.unmark_op(op);
        }
    }

    fn unmark_op(&self, op: &mut DOp) {
        super::grow(|| match op {
            DOp::OutputOp(o) => {
                if output_index(&o.name).is_some() {
                    let rest = o.name[1..].split_once(OUTPUT_MARK).unwrap().1;
                    o.name = rest.to_string();
                }
            }
            DOp::ForkOp(o) => o.paths.iter_mut().for_each(|p| self.unmark_seq(p)),
            DOp::ScatterOp(o) => o.paths.iter_mut().for_each(|p| self.unmark_seq(p)),
            DOp::SwitchOp(o) => {
                self.unmark_expr_opt(&mut o.expr);
                o.cases.iter_mut().for_each(|c| {
                    self.unmark_expr_opt(&mut c.expr);
                    self.unmark_seq(&mut c.path)
                })
            }
            _ => visit_op_exprs(op, &mut |e| self.unmark_expr_opt(e)),
        })
    }

    fn unmark_expr_opt(&self, e: &mut Option<DExpr>) {
        if let Some(e) = e {
            self.unmark_expr(e);
        }
    }

    fn unmark_expr(&self, e: &mut DExpr) {
        super::grow(|| {
            if let DExpr::SubqueryExpr(s) = e {
                self.unmark_seq(&mut s.body);
                return;
            }
            visit_expr_children(e, &mut |c| self.unmark_expr_opt(c));
        })
    }
}

fn output_index(name: &str) -> Option<usize> {
    let rest = name.strip_prefix(OUTPUT_MARK)?;
    let (k, _) = rest.split_once(OUTPUT_MARK)?;
    k.parse().ok()
}

/// Calls `f` on each expression held directly by `op` (not in nested
/// sequences).
pub(crate) fn visit_op_exprs(op: &mut DOp, f: &mut dyn FnMut(&mut Option<DExpr>)) {
    fn assigns(a: &mut [dag::Assignment], f: &mut dyn FnMut(&mut Option<DExpr>)) {
        for a in a {
            f(&mut a.lhs);
            f(&mut a.rhs);
        }
    }
    fn sorts(s: &mut [dag::SortExpr], f: &mut dyn FnMut(&mut Option<DExpr>)) {
        for s in s {
            f(&mut s.key);
        }
    }
    fn vec(v: &mut [DExpr], f: &mut dyn FnMut(&mut Option<DExpr>)) {
        for e in v.iter_mut() {
            let mut o = Some(std::mem::replace(e, dag::BadExpr {}.into()));
            f(&mut o);
            *e = o.unwrap();
        }
    }
    match op {
        DOp::AggregateOp(o) => {
            assigns(&mut o.keys, f);
            assigns(&mut o.aggs, f);
        }
        DOp::CountOp(o) => f(&mut o.expr),
        DOp::DebugOp(o) => {
            f(&mut o.expr);
            f(&mut o.filter);
        }
        DOp::DistinctOp(o) => f(&mut o.expr),
        DOp::DropOp(o) => vec(&mut o.args, f),
        DOp::FilterOp(o) => f(&mut o.expr),
        DOp::HashJoinOp(o) => {
            f(&mut o.left_key);
            f(&mut o.right_key);
        }
        DOp::JoinOp(o) => f(&mut o.cond),
        DOp::MergeOp(o) => sorts(&mut o.exprs, f),
        DOp::PutOp(o) => assigns(&mut o.args, f),
        DOp::RenameOp(o) => assigns(&mut o.args, f),
        DOp::SortOp(o) => sorts(&mut o.exprs, f),
        DOp::TopOp(o) => sorts(&mut o.exprs, f),
        DOp::UnnestOp(o) => f(&mut o.expr),
        DOp::ValuesOp(o) => vec(&mut o.exprs, f),
        DOp::RobotScan(o) => {
            f(&mut o.expr);
            f(&mut o.filter);
            f(&mut o.method);
            f(&mut o.headers);
            f(&mut o.body);
        }
        _ => {}
    }
}

/// Calls `f` on each direct child expression of `e`.
pub(crate) fn visit_expr_children(e: &mut DExpr, f: &mut dyn FnMut(&mut Option<DExpr>)) {
    fn vec(v: &mut [DExpr], f: &mut dyn FnMut(&mut Option<DExpr>)) {
        for e in v.iter_mut() {
            let mut o = Some(std::mem::replace(e, dag::BadExpr {}.into()));
            f(&mut o);
            *e = o.unwrap();
        }
    }
    match e {
        DExpr::AggExpr(e) => {
            f(&mut e.expr);
            vec(&mut e.params, f);
            f(&mut e.filter);
        }
        DExpr::ArrayExpr(e) => vector_elems(&mut e.elems, f),
        DExpr::SetExpr(e) => vector_elems(&mut e.elems, f),
        DExpr::BinaryExpr(e) => {
            f(&mut e.lhs);
            f(&mut e.rhs);
        }
        DExpr::CallExpr(e) => vec(&mut e.args, f),
        DExpr::CondExpr(e) => {
            f(&mut e.cond);
            f(&mut e.then);
            f(&mut e.r#else);
        }
        DExpr::DotExpr(e) => f(&mut e.lhs),
        DExpr::IndexExpr(e) => {
            f(&mut e.expr);
            f(&mut e.index);
        }
        DExpr::IsNullExpr(e) => f(&mut e.expr),
        DExpr::TypeAssertExpr(e) => {
            f(&mut e.expr);
            f(&mut e.r#type);
        }
        DExpr::MatchExpr(e) => {
            f(&mut e.expr);
            for c in e.cases.iter_mut() {
                f(&mut c.r#type);
                f(&mut c.input);
                f(&mut c.expr);
            }
            f(&mut e.r#else);
            f(&mut e.else_input);
        }
        DExpr::MapCallExpr(e) => {
            f(&mut e.expr);
            if let Some(l) = &mut e.lambda {
                vec(&mut l.args, f);
            }
        }
        DExpr::MapExpr(e) => {
            for en in e.entries.iter_mut() {
                f(&mut en.key);
                f(&mut en.value);
            }
        }
        DExpr::RecordExpr(e) => {
            for el in e.elems.iter_mut() {
                match el {
                    dag::RecordElem::Spread(s) => f(&mut s.expr),
                    dag::RecordElem::Field(fl) => f(&mut fl.value),
                }
            }
        }
        DExpr::RegexpMatchExpr(e) => f(&mut e.expr),
        DExpr::RegexpSearchExpr(e) => f(&mut e.expr),
        DExpr::SearchExpr(e) => f(&mut e.expr),
        DExpr::SemiJoinExpr(e) => {
            f(&mut e.r#ref);
            f(&mut e.pred);
            f(&mut e.join);
        }
        DExpr::SliceExpr(e) => {
            f(&mut e.expr);
            f(&mut e.from);
            f(&mut e.to);
        }
        DExpr::StringMatchExpr(e) => f(&mut e.expr),
        DExpr::UnaryExpr(e) => f(&mut e.operand),
        DExpr::SubqueryExpr(_)
        | DExpr::BadExpr(_)
        | DExpr::PrimitiveExpr(_)
        | DExpr::ThisExpr(_)
        | DExpr::TypeExpr(_) => {}
    }
}

fn vector_elems(elems: &mut [dag::VectorElem], f: &mut dyn FnMut(&mut Option<DExpr>)) {
    for el in elems.iter_mut() {
        match el {
            dag::VectorElem::Spread(s) => f(&mut s.expr),
            dag::VectorElem::VectorValue(v) => f(&mut v.expr),
        }
    }
}

pub(crate) fn empty_pushdown() -> dag::Pushdown {
    dag::Pushdown {
        has_projection: false,
        projection: Vec::new(),
        type_projection: Vec::new(),
        assert_projection: Vec::new(),
        guard_projection: Vec::new(),
        type_paths: Vec::new(),
        data_filter: None,
        meta_filter: None,
        search_filter: None,
        unordered: false,
    }
}

/// Go's `collectThis`.
pub(crate) fn collect_this(mut seq: DSeq) -> DSeq {
    let collect = dag::Assignment {
        lhs: Some(dag_this(sem::new_chain(&["collect"]))),
        rhs: Some(
            dag::AggExpr {
                name: "collect".into(),
                distinct: false,
                expr: Some(dag_this(Vec::new())),
                params: Vec::new(),
                filter: None,
            }
            .into(),
        ),
    };
    seq.push(
        dag::AggregateOp {
            limit: 0,
            keys: Vec::new(),
            aggs: vec![collect],
            partials_in: false,
            partials_out: false,
        }
        .into(),
    );
    seq.push(
        dag::ValuesOp {
            exprs: vec![dag_this(sem::new_chain(&["collect"]))],
        }
        .into(),
    );
    seq
}

pub(crate) fn dag_this(chain: dag::Chain) -> DExpr {
    dag::ThisExpr { chain }.into()
}

/// Go's `dag.NewRecordExprFromAssignments`.
pub(crate) fn new_record_expr_from_assignments(
    assignments: Vec<dag::Assignment>,
) -> Result<DExpr, String> {
    let mut rec = dag::RecordExpr { elems: Vec::new() };
    for a in assignments {
        let Some(DExpr::ThisExpr(lhs)) = &a.lhs else {
            return Err(format!("dynamic field name not supported: {:?}", a.lhs));
        };
        add_chain_to_record_expr(&mut rec, &lhs.chain, a.rhs.clone());
    }
    Ok(rec.into())
}

fn add_chain_to_record_expr(rec: &mut dag::RecordExpr, chain: &[dag::ChainElem], e: Option<DExpr>) {
    if chain.len() == 1 {
        rec.elems.push(
            dag::Field {
                name: chain[0].id.clone(),
                value: e,
            }
            .into(),
        );
        return;
    }
    let i = rec
        .elems
        .iter()
        .position(|el| matches!(el, dag::RecordElem::Field(f) if f.name == chain[0].id));
    let i = match i {
        Some(i) => i,
        None => {
            rec.elems.push(
                dag::Field {
                    name: chain[0].id.clone(),
                    value: Some(dag::RecordExpr { elems: Vec::new() }.into()),
                }
                .into(),
            );
            rec.elems.len() - 1
        }
    };
    let dag::RecordElem::Field(f) = &mut rec.elems[i] else {
        unreachable!()
    };
    let Some(DExpr::RecordExpr(inner)) = &mut f.value else {
        panic!("addChainToRecordExpr: field is not a record expression")
    };
    add_chain_to_record_expr(inner, &chain[1..], e);
}

/// Calls `f` on each sequence held directly by `op`.
pub(crate) fn visit_op_seqs(op: &mut DOp, f: &mut dyn FnMut(&mut DSeq)) {
    match op {
        DOp::ForkOp(o) => o.paths.iter_mut().for_each(f),
        DOp::ScatterOp(o) => o.paths.iter_mut().for_each(f),
        DOp::SwitchOp(o) => o.cases.iter_mut().for_each(|c| f(&mut c.path)),
        _ => {}
    }
}
