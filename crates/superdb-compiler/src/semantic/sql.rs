//! Translating SQL queries.
//!
//! Go: `compiler/semantic/sql.go`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use superdb::{Context, Field, Type, Value};

use super::Translator;
use super::astloc::Located;
use super::projection::{expr_match, replace_groupings};
use super::schema::{
    JoinScope, JoinUsingScope, RelScope, SelectScope, StaticTable, SubqueryScope, add_table_alias,
    bad_rel, bad_table,
};
use super::sem::{self, Node, Seq};
use super::untyped::{Need, ScopeError};
use crate::ast;

pub struct SqlCte {
    pub node: ast::SQLCTE,
    /// The SQL scope around the WITH clause, not that of the SELECT that reads the
    /// CTE.
    pub sql: Option<RelScope>,
    pub body: Option<std::rc::Rc<Seq>>,
    pub table: Option<Rc<StaticTable>>,
}

#[derive(Clone)]
pub struct Column {
    pub name: String,
    pub ast_expr: ast::Expr,
    /// Go's nil semExpr: the expression hasn't been translated yet.
    pub sem_expr: Option<sem::Expr>,
    pub typ: Option<Type>,
    pub lateral: bool,
}

#[derive(Clone)]
pub struct ExprLoc {
    pub loc: Node,
    pub expr: sem::Expr,
    pub typ: Type,
}

fn bad_seq() -> Seq {
    vec![sem::Op::Bad(sem::BadOp { node: sem::NONE })]
}

impl Translator {
    /// Analyze a SQL select expression which may have arbitrary nested subqueries
    /// and may or may not have its sources embedded.
    fn sql_select(
        &mut self,
        sel: &ast::SQLSelect,
        demand: &[ast::Expr],
        seq: Seq,
        parent_type: Option<&Type>,
    ) -> (Seq, RelScope) {
        if sel.selection.args.is_empty() {
            self.error(sel.loc, "SELECT clause has no selection");
            return (seq, bad_rel());
        }
        let (mut seq, mut from_scope) =
            self.select_from(sel.loc, sel.from.as_ref(), seq, parent_type);
        if from_scope.is_bad() {
            return (seq, bad_rel());
        }
        if let Some(outer) = self.sql_scope() {
            from_scope = RelScope::Subquery(Rc::new(SubqueryScope {
                outer,
                inner: from_scope,
            }));
        }
        let scope = Rc::new(RefCell::new(SelectScope::new(from_scope.clone())));
        self.with_sql_scope(RelScope::Select(scope.clone()), |t| {
            t.sql_select_body(sel, demand, &mut seq, &scope, &from_scope)
        });
        (seq, RelScope::Select(scope))
    }

    fn sql_select_body(
        &mut self,
        sel: &ast::SQLSelect,
        demand: &[ast::Expr],
        seq: &mut Seq,
        scope: &Rc<RefCell<SelectScope>>,
        from_scope: &RelScope,
    ) {
        // We first form column slots (and expand *'s) but delay analysis of expressions.
        let unknown = self.unknown();
        let from_type = from_scope.super_type(&self.sctx, &unknown);
        let mut in_type = self
            .sctx
            .must_lookup_type_record(vec![Field::new("in", from_type)]);
        let columns = self.form_projection(scope, &sel.selection.args, &in_type);
        scope.borrow_mut().columns = columns;
        let mut where_ = None;
        if let Some(w) = &sel.where_ {
            let (e, typ) = self.expr(w, &in_type);
            self.ck_boolean(w.loc(), &typ);
            // The rest of the SELECT operates on the values where the
            // WHERE clause is true.
            let narrowed = self.ck_narrow(&in_type, &e);
            if let Type::Record(_) = narrowed {
                in_type = narrowed;
            }
            where_ = Some(e);
        }
        scope.borrow_mut().lateral = true;
        let groupings = self.group_by(scope, &sel.group_by, &in_type);
        {
            let mut s = scope.borrow_mut();
            s.groupings = groupings;
            s.agg_ok = true;
        }
        // Make sure any aggs needed by ORDER BY and HAVING are computed and
        // placed into the scope.aggs table.
        self.push_errs();
        for e in demand {
            self.expr(e, &in_type);
        }
        if let Some(h) = &sel.having {
            scope.borrow_mut().lateral = false;
            self.expr(h, &in_type);
            scope.borrow_mut().lateral = true;
        }
        self.pop_errs();

        // Next analyze all the columns so we know if there are aggregate functions.
        scope.borrow_mut().lateral = false;
        self.projection(scope, &in_type);
        scope.borrow_mut().lateral = true;
        let grouped = scope.borrow().is_grouped();
        if grouped {
            // Match grouping expressions in the projected column expressions.
            self.replace_groupings_in_columns(scope);
        } else if let Some(h) = &sel.having {
            self.error(
                h.loc(),
                "HAVING clause requires aggregation functions and/or a GROUP BY clause",
            );
        }
        // Now we stitch together the fragments into pipeline operators.
        let mut out = std::mem::take(seq);
        out = values_expr(wrap_this(sel.loc, "in"), out);
        if let Some(w) = where_ {
            out.push(sem::new_filter(sel.where_.as_ref().unwrap().loc(), w));
        }
        if grouped {
            out = self.gen_aggregate(sel.loc, scope, out);
            out = values_expr(wrap_this(sel.loc, "g"), out);
        }
        let columns = scope.borrow().columns.clone();
        let (o, table) = self.emit_projection(&columns, grouped, out);
        out = o;
        scope.borrow_mut().out = table;
        if let Some(h) = &sel.having {
            let unknown = self.unknown();
            let typ = RelScope::Select(scope.clone()).super_type(&self.sctx, &unknown);
            let save = scope.borrow_mut().out.take();
            scope.borrow_mut().lateral = false;
            let having = self.grouped_expr(scope, h, &typ);
            {
                let mut s = scope.borrow_mut();
                s.out = save;
                s.lateral = true;
            }
            if let Some((having, typ)) = having {
                self.ck_boolean(h.loc(), &typ);
                out.push(sem::new_filter(h.loc(), having));
            }
        }
        if sel.distinct {
            let out_table = scope.borrow().out.clone();
            let this = sem::ThisExpr {
                node: sel.loc,
                chain: sem::new_chain(&["out"]),
            };
            out = self.gen_distinct(sel.loc, this, &[out_table], out);
        }
        *seq = out;
    }

    /// groupedExpr translates e in the context of any grouping expressions.
    pub fn grouped_expr(
        &mut self,
        scope: &Rc<RefCell<SelectScope>>,
        e: &ast::Expr,
        in_type: &Type,
    ) -> Option<(sem::Expr, Type)> {
        if !scope.borrow().is_grouped() {
            return Some(self.expr(e, in_type));
        }
        let save = scope.borrow().grouped;
        scope.borrow_mut().grouped = true;
        let (expr, typ) = self.expr(e, in_type);
        let groupings = scope.borrow().groupings.clone();
        let (out, ok) = replace_groupings(self, expr, &groupings);
        scope.borrow_mut().grouped = save;
        if ok {
            // Note that the replacements do not change the type here...
            return Some((out, typ));
        }
        None
    }

    fn replace_groupings_in_columns(&mut self, scope: &Rc<RefCell<SelectScope>>) {
        let (mut columns, groupings) = {
            let s = scope.borrow();
            (s.columns.clone(), s.groupings.clone())
        };
        for c in columns.iter_mut() {
            let sem_expr = c.sem_expr.take().unwrap_or_else(sem::Expr::bad);
            if expr_match(&sem_expr, &groupings).is_some() {
                // A column that's a group key has the key's type, whose
                // options are unwrapped, but with null for a none.
                let typ = c.typ.clone().unwrap_or_else(|| self.unknown());
                let t = self.ck_unwrap_options(&typ);
                let t = self.ck_none_as_missing(&t);
                c.typ = Some(self.ck_missing_as_null(&t));
            }
            c.sem_expr = Some(replace_groupings(self, sem_expr, &groupings).0);
        }
        scope.borrow_mut().columns = columns;
    }

    fn form_projection(
        &mut self,
        scope: &Rc<RefCell<SelectScope>>,
        input: &[ast::SQLAsExpr],
        in_type: &Type,
    ) -> Vec<Column> {
        let mut out = Vec::new();
        let mut scores = HashMap::new();
        let sel = RelScope::Select(scope.clone());
        for as_ in input {
            if let ast::Expr::StarExpr(star) = &as_.expr {
                // expand * and table.* expressions
                let paths = match sel.star(star.loc, &star.table, &[]) {
                    Ok(p) => p,
                    Err(err) => {
                        self.scope_error(as_.loc, Need::Star(&star.table), &err);
                        Vec::new()
                    }
                };
                for p in paths {
                    let typ = self.ck_this_expr(star.loc, &p, in_type);
                    let path = sem::chain_path(&p.chain);
                    let name = self.as_name(as_.label.as_ref(), None, Some(&path));
                    out.push(Column {
                        name: dedup(&mut scores, name),
                        ast_expr: as_.expr.clone(),
                        sem_expr: Some(sem::Expr::This(p)),
                        typ: Some(typ),
                        lateral: false,
                    });
                }
                continue;
            }
            let lateral = as_.label.as_ref().is_some_and(|l| !l.name.is_empty());
            let name = self.as_name(as_.label.as_ref(), Some(&as_.expr), None);
            out.push(Column {
                name: dedup(&mut scores, name),
                ast_expr: as_.expr.clone(),
                sem_expr: None,
                typ: None,
                lateral,
            });
        }
        out
    }

    fn as_name(
        &mut self,
        label: Option<&ast::ID>,
        expr: Option<&ast::Expr>,
        path: Option<&[String]>,
    ) -> String {
        if let Some(label) = label {
            if label.name.is_empty() {
                self.error(label.loc, "column alias cannot be an empty string");
            }
            return label.name.clone();
        }
        if let Some(ast::Expr::IDExpr(id)) = expr
            && id.id.name == "this"
        {
            return "that".into();
        }
        if let Some(path) = path {
            // Go indexes path[len(path)-1], which panics on an empty path
            // (e.g., * on a table with a column named by this).
            return path.last().cloned().unwrap_or_default();
        }
        super::expr::derive_name_from_expr(expr.expect("as_name"))
    }

    fn projection(&mut self, scope: &Rc<RefCell<SelectScope>>, in_type: &Type) {
        let n = scope.borrow().columns.len();
        for k in 0..n {
            // Translates all expressions that weren't already expanded
            // from * patterns.
            let ast_expr = {
                let s = scope.borrow();
                if s.columns[k].sem_expr.is_some() {
                    continue;
                }
                s.columns[k].ast_expr.clone()
            };
            let (e, typ) = self.expr(&ast_expr, in_type);
            let mut s = scope.borrow_mut();
            s.columns[k].sem_expr = Some(e);
            s.columns[k].typ = Some(typ);
        }
    }

    fn emit_projection(
        &mut self,
        columns: &[Column],
        grouped: bool,
        mut seq: Seq,
    ) -> (Seq, Option<Rc<StaticTable>>) {
        if columns.is_empty() {
            return (seq, None);
        }
        let mut outs = Vec::new();
        let mut fields = Vec::new();
        for c in columns {
            outs.push(sem::RecordElem::Field(sem::FieldElem {
                node: c.ast_expr.loc(),
                name: c.name.clone(),
                value: c.sem_expr.clone().unwrap_or_else(sem::Expr::bad),
            }));
            let typ = c.typ.clone().unwrap_or_else(|| self.unknown());
            fields.push(Field::new(c.name.clone(), typ));
        }
        let in_ = if grouped { "g" } else { "in" };
        let loc = columns[0].ast_expr.loc(); //XXX
        let e = sem::Expr::Record(sem::RecordExpr {
            node: loc,
            elems: vec![
                sem::RecordElem::Field(sem::FieldElem {
                    node: loc,
                    name: in_.into(),
                    value: sem::new_this(loc, sem::new_chain(&[in_])),
                }),
                sem::RecordElem::Field(sem::FieldElem {
                    node: loc,
                    name: "out".into(),
                    value: sem::Expr::Record(sem::RecordExpr {
                        node: loc,
                        elems: outs,
                    }),
                }),
            ],
        });
        let out_type = self.sctx.must_lookup_type_record(fields);
        seq.push(sem::new_values(loc, vec![e]));
        (
            seq,
            Some(Rc::new(StaticTable {
                typ: Some(out_type),
                ..StaticTable::default()
            })),
        )
    }

    fn gen_aggregate(
        &mut self,
        loc: ast::Loc,
        scope: &Rc<RefCell<SelectScope>>,
        mut seq: Seq,
    ) -> Seq {
        let (aggs, groupings) = {
            let s = scope.borrow();
            (s.aggs.clone(), s.groupings.clone())
        };
        let mut agg_cols = Vec::new();
        for (k, agg) in aggs.into_iter().enumerate() {
            agg_cols.push(sem::Assignment {
                node: agg.node,
                lhs: sem::new_this(agg.node, sem::new_chain(&[agg_tmp(k)])),
                rhs: sem::Expr::AggFunc(agg),
            });
        }
        let mut key_cols = Vec::new();
        for (k, e) in groupings.into_iter().enumerate() {
            let mut key = e.expr;
            if self.ck_may_be_none_key(&e.typ) {
                // SQL has no none, so a none key is in the group of null,
                // and the key is null.
                key = self.none_as_null(e.loc, key);
            }
            key_cols.push(sem::Assignment {
                node: e.loc,
                lhs: sem::new_this(loc, sem::new_chain(&[group_tmp(k)])),
                rhs: key,
            });
        }
        seq.push(sem::Op::Aggregate(sem::AggregateOp {
            node: loc,
            limit: 0,
            keys: key_cols,
            aggs: agg_cols,
        }));
        seq
    }

    /// noneAsNull returns an expression whose value is null where e is a none
    /// and otherwise is e with any option unwrapped.
    fn none_as_null(&self, n: Node, e: sem::Expr) -> sem::Expr {
        sem::new_binary(
            n,
            "??",
            e,
            sem::new_literal(n, &Value::Null, &Type::NULL, Some(&self.defs)),
        )
    }

    /// selectFrom analyzes the FROM clause.  in_type is from the immediate
    /// pipe parent in a top-level select, None otherwise.
    fn select_from(
        &mut self,
        loc: ast::Loc,
        from: Option<&ast::SQLTableExpr>,
        seq: Seq,
        in_type: Option<&Type>,
    ) -> (Seq, RelScope) {
        let Some(from) = from else {
            // No FROM clause means the pipe parent is providing input.
            if in_type.is_none_or(|t| *t == Type::NULL) {
                // Model no or null input as an input table so that column checks fail.
                let empty = self.sctx.must_lookup_type_record(Vec::new());
                return (seq, self.new_table_from_type(Some(&empty), &Seq::new()));
            }
            let table = self.new_table_from_type(in_type, &seq);
            return (seq, table);
        };
        let off = seq.len();
        let has_parent = off > 0;
        let (mut seq, scope) = self.sql_table_expr(from, seq);
        if off >= seq.len() {
            // The chain didn't get lengthened so semFrom must have encountered
            // an error...
            return (seq, bad_rel());
        }
        // If we have parents with both a from and select, report an error but
        // only if it's not a RobotScan where the parent feeds the from operator.
        if !matches!(seq[off], sem::Op::RobotScan(_)) && has_parent {
            self.error(
                loc,
                "SELECT cannot have both an embedded FROM clause and input from parents",
            );
            seq.push(sem::Op::Bad(sem::BadOp { node: sem::NONE }));
            return (seq, bad_rel());
        }
        (seq, scope)
    }

    fn sql_values(&mut self, values: &ast::SQLValues, mut seq: Seq) -> (Seq, Rc<StaticTable>) {
        let mut exprs = Vec::with_capacity(values.exprs.len());
        let mut types = Vec::with_capacity(values.exprs.len());
        for ast_expr in &values.exprs {
            let (e, typ) = self.expr(ast_expr, &Type::NULL);
            exprs.push(e);
            types.push(typ);
        }
        seq.push(sem::new_values(values.loc, exprs));
        let table = self.infer_schema(values.loc, &types);
        (seq, table)
    }

    fn infer_schema(&mut self, loc: Node, types: &[Type]) -> Rc<StaticTable> {
        let fused = self.ck_fuse(types);
        let under = fused.under().clone();
        if !matches!(under, Type::Record(_)) {
            self.error(loc, "VALUES clause must have records or tuples");
            return bad_table();
        }
        Rc::new(StaticTable {
            typ: Some(under),
            ..StaticTable::default()
        })
    }

    /// genDistinct appends a distinct operator for the rows given by e.
    fn gen_distinct(
        &mut self,
        loc: Node,
        e: sem::ThisExpr,
        tables: &[Option<Rc<StaticTable>>],
        mut seq: Seq,
    ) -> Seq {
        let Some(table) = &tables[0] else {
            seq.push(sem::Op::Distinct(sem::DistinctOp {
                node: loc,
                expr: sem::Expr::This(e),
                tuple: false,
            }));
            return seq;
        };
        let mut elems = Vec::new();
        for (k, f) in table.fields().iter().enumerate() {
            // A column whose value is a plain none is absent from the
            // row, so it's read with ?., and as in GROUP BY, a none
            // column is null in the key, whichever table it comes from.
            let mut chain = e.chain.clone();
            sem::chain_append(&mut chain, &f.name, true);
            let mut col = sem::new_this(loc, chain);
            let may_be_none = tables.iter().any(|t| match t {
                None => true,
                Some(t) => {
                    let typ = t.fields()[k].ty.clone();
                    self.ck_may_be_none_key(&typ)
                }
            });
            if may_be_none {
                col = self.none_as_null(loc, col);
            }
            elems.push(sem::RecordElem::Field(sem::FieldElem {
                node: loc,
                name: f.name.clone(),
                value: col,
            }));
        }
        seq.push(sem::Op::Distinct(sem::DistinctOp {
            node: loc,
            expr: sem::Expr::Record(sem::RecordExpr { node: loc, elems }),
            tuple: true,
        }));
        seq
    }

    pub fn sql_from_pipe(&mut self, pipe: &ast::SQLPipe, seq: Seq) -> (Seq, RelScope) {
        if let Some(query) = maybe_sql_query_body(pipe) {
            let (seq, scope) = self.sql_query_body(query, &[], seq, None);
            let (seq, table) = scope.end_scope(query.loc(), seq);
            return (seq, RelScope::Static(table));
        }
        if !seq.is_empty()
            && let Some(bad) = self.has_from_parent(pipe.loc, &seq)
        {
            return (bad, bad_rel());
        }
        // We pass in type null for initial type here since we know a pipe subquery inside
        // of a sql table expression must always have a data source.
        let (seq, typ) = self.seq(&pipe.body, Type::NULL);
        let table = self.new_table_from_type(Some(&typ), &seq);
        (seq, table)
    }

    pub fn sql_query_body(
        &mut self,
        query: &ast::SQLQueryBody,
        demand: &[ast::Expr],
        seq: Seq,
        pipe_type: Option<&Type>,
    ) -> (Seq, RelScope) {
        super::grow(|| self.off_sql_rows(|t| t.sql_query_body_inner(query, demand, seq, pipe_type)))
    }

    fn sql_query_body_inner(
        &mut self,
        query: &ast::SQLQueryBody,
        demand: &[ast::Expr],
        seq: Seq,
        pipe_type: Option<&Type>,
    ) -> (Seq, RelScope) {
        match query {
            ast::SQLQueryBody::SQLSelect(q) => self.sql_select(q, demand, seq, pipe_type),
            ast::SQLQueryBody::SQLValues(q) => {
                let (seq, t) = self.sql_values(q, seq);
                (seq, RelScope::Static(t))
            }
            ast::SQLQueryBody::SQLQuery(q) => {
                let old = q.with.as_ref().map(|w| self.sql_with(w));
                let out = self.sql_query(q, seq, pipe_type);
                if let Some(old) = old {
                    self.scope.borrow_mut().ctes = old;
                }
                out
            }
            ast::SQLQueryBody::SQLUnion(q) => {
                let (left, left_scope) = self.sql_query_body(&q.left, &[], seq.clone(), None);
                let (left, left_table) = left_scope.end_scope(q.left.loc(), left);
                let (right, right_scope) = self.sql_query_body(&q.right, &[], seq, None);
                let (mut right, right_table) = right_scope.end_scope(q.right.loc(), right);
                if left_table.bad || right_table.bad {
                    return (right, bad_rel());
                }
                if left_table.width() != right_table.width() {
                    self.error(
                        q.loc,
                        "set operations can only be applied to sources with the same number of columns",
                    );
                    return (bad_seq(), bad_rel());
                }
                let same_names = left_table
                    .fields()
                    .iter()
                    .zip(right_table.fields())
                    .all(|(f1, f2)| f1.name == f2.name);
                if !same_names {
                    // Rename fields on the right to match the left.
                    let mut elems = Vec::new();
                    for (i, col) in left_table.fields().iter().enumerate() {
                        elems.push(sem::RecordElem::Field(sem::FieldElem {
                            node: sem::NONE,
                            name: col.name.clone(),
                            value: sem::Expr::Index(sem::IndexExpr {
                                node: sem::NONE,
                                expr: Box::new(sem::new_this(sem::NONE, Vec::new())),
                                index: Box::new(sem::new_literal(
                                    sem::NONE,
                                    &Value::Int64(i as i64),
                                    &Type::INT64,
                                    Some(&self.defs),
                                )),
                                base1: false,
                            }),
                        }));
                    }
                    right.push(sem::new_values(
                        sem::NONE,
                        vec![sem::Expr::Record(sem::RecordExpr {
                            node: sem::NONE,
                            elems,
                        })],
                    ));
                }
                let mut out = vec![
                    sem::Op::Fork(sem::ForkOp {
                        node: q.loc,
                        paths: vec![left, right],
                    }),
                    // This used to be dag.Combine but we don't have combine in the sem tree,
                    // so we use a merge here.
                    sem::Op::Merge(sem::MergeOp {
                        node: q.loc,
                        exprs: Vec::new(),
                    }),
                ];
                if q.distinct {
                    let this = sem::ThisExpr {
                        node: q.loc,
                        chain: Vec::new(),
                    };
                    out = self.gen_distinct(
                        q.loc,
                        this,
                        &[Some(left_table.clone()), Some(right_table)],
                        out,
                    );
                }
                (out, RelScope::Static(left_table))
            }
        }
    }

    fn sql_query(
        &mut self,
        q: &ast::SQLQuery,
        seq: Seq,
        pipe_type: Option<&Type>,
    ) -> (Seq, RelScope) {
        let demand = match &q.order_by {
            Some(ob) => exprs_from_sort_exprs(&ob.exprs),
            None => Vec::new(),
        };
        let (mut seq, scope) = self.sql_query_body(&q.body, &demand, seq, pipe_type);
        if scope.is_bad() {
            return (seq, scope);
        }
        if let Some(ob) = &q.order_by {
            let unknown = self.unknown();
            let typ = scope.super_type(&self.sctx, &unknown);
            seq = self.order_by(ob, &scope, seq, &typ);
        }
        if let Some(limoff) = &q.limit {
            if let Some(off) = &limoff.offset {
                let count = self.must_eval_positive_integer(off);
                seq.push(sem::Op::Skip(sem::SkipOp {
                    node: off.loc(),
                    count,
                }));
            }
            if let Some(lim) = &limoff.limit {
                let count = self.must_eval_positive_integer(lim);
                seq.push(sem::Op::Head(sem::HeadOp {
                    node: lim.loc(),
                    count,
                }));
            }
        }
        (seq, scope)
    }

    fn order_by(
        &mut self,
        op: &ast::SQLOrderBy,
        scope: &RelScope,
        mut seq: Seq,
        in_type: &Type,
    ) -> Seq {
        let exprs = self.with_sql_scope(scope.clone(), |t| {
            let mut exprs = Vec::new();
            for e in &op.exprs {
                exprs.push(t.sort_expr(Some(scope), e, false, in_type));
            }
            exprs
        });
        seq.push(sem::Op::Sort(sem::SortOp {
            node: op.loc,
            exprs,
            reverse: false,
        }));
        seq
    }

    fn sql_with(&mut self, with: &ast::SQLWith) -> HashMap<String, Rc<RefCell<SqlCte>>> {
        if with.recursive {
            self.error(with.loc, "recursive WITH queries not currently supported");
        }
        let old = self.scope.borrow().ctes.clone();
        let sql = self.sql_scope();
        for c in &with.ctes {
            let name = c.name.name.to_lowercase();
            if self.scope.borrow().ctes.contains_key(&name) {
                self.error(c.name.loc, "duplicate WITH clause name");
            }
            self.scope.borrow_mut().ctes.insert(
                name,
                Rc::new(RefCell::new(SqlCte {
                    node: c.clone(),
                    sql: sql.clone(),
                    body: None,
                    table: None,
                })),
            );
        }
        old
    }

    pub fn sql_cross_join(&mut self, join: &ast::SQLCrossJoin, seq: Seq) -> (Seq, RelScope) {
        if !seq.is_empty() {
            self.error(
                join.loc,
                "SQL cross join cannot inherit data from pipeline parent",
            );
        }
        let (left_seq, left_scope) = self.sql_table_expr(&join.left, Seq::new());
        self.sql_append_cross_join(join.loc, left_seq, left_scope, &join.right)
    }

    fn sql_append_cross_join(
        &mut self,
        node: Node,
        left_seq: Seq,
        left_scope: RelScope,
        rhs: &ast::SQLTableExpr,
    ) -> (Seq, RelScope) {
        let (right_seq, right_scope) = self.sql_table_expr(rhs, Seq::new());
        let sch = RelScope::Join(Rc::new(JoinScope {
            left: left_scope,
            right: right_scope,
        }));
        let par = sem::Op::Fork(sem::ForkOp {
            node: sem::NONE,
            paths: vec![left_seq, right_seq],
        });
        let join = sem::Op::Join(sem::JoinOp {
            node,
            style: "cross".into(),
            left_alias: "left".into(),
            right_alias: "right".into(),
            cond: None,
        });
        (vec![par, join], sch)
    }

    pub fn sql_join(&mut self, join: &ast::SQLJoin, seq: Seq) -> (Seq, RelScope) {
        if !seq.is_empty() {
            self.error(
                join.loc,
                "SQL join cannot inherit data from pipeline parent",
            );
        }
        let (left_seq, left_scope) = self.sql_table_expr(&join.left, Seq::new());
        let (right_seq, right_scope) = self.sql_table_expr(&join.right, Seq::new());
        let js = Rc::new(JoinScope {
            left: left_scope,
            right: right_scope,
        });
        let scope = if let ast::JoinCond::JoinUsingCond(using) = &join.cond {
            RelScope::JoinUsing(Rc::new(JoinUsingScope::new(
                js,
                ids_to_strings(&using.fields),
            )))
        } else {
            RelScope::Join(js)
        };
        let unknown = self.unknown();
        let typ = scope.super_type(&self.sctx, &unknown);
        let cond = self.with_sql_scope(scope.clone(), |t| t.sql_join_cond(&join.cond, &typ));
        let style = if join.style.is_empty() {
            "inner".to_string()
        } else {
            join.style.clone()
        };
        let par = sem::Op::Fork(sem::ForkOp {
            node: sem::NONE,
            paths: vec![left_seq, right_seq],
        });
        let dag_join = sem::Op::Join(sem::JoinOp {
            node: join.loc,
            style,
            left_alias: "left".into(),
            right_alias: "right".into(),
            cond: Some(cond),
        });
        (vec![par, dag_join], scope)
    }

    fn sql_join_cond(&mut self, cond: &ast::JoinCond, typ: &Type) -> sem::Expr {
        match cond {
            ast::JoinCond::JoinOnCond(cond) => {
                let (e, typ) = self.expr(&cond.expr, typ);
                self.ck_boolean(cond.expr.loc(), &typ);
                e
            }
            ast::JoinCond::JoinUsingCond(cond) => {
                let scope = self.sql_scope();
                let Some(RelScope::JoinUsing(jus)) = &scope else {
                    panic!("USING condition outside of join-using scope");
                };
                let jsch = jus.join.clone();
                let mut exprs = Vec::new();
                for id in &cond.fields {
                    let (left, _, err) = jsch.left.resolve_unqualified(&id.name);
                    if let Some(err) = err {
                        self.scope_error(id.loc, Need::Using(&id.name), &err);
                        continue;
                    }
                    let Some(left) = left else {
                        self.error(
                            id.loc,
                            format!(
                                "column {} in USING clause does not exist in left table",
                                super::scope::quote(&id.name)
                            ),
                        );
                        continue;
                    };
                    let (right, _, err) = jsch.right.resolve_unqualified(&id.name);
                    if let Some(err) = err {
                        self.scope_error(id.loc, Need::Using(&id.name), &err);
                        continue;
                    }
                    let Some(right) = right else {
                        self.error(
                            id.loc,
                            format!(
                                "column {} in USING clause does not exist in right table",
                                super::scope::quote(&id.name)
                            ),
                        );
                        continue;
                    };
                    let mut lp = vec!["left".to_string()];
                    lp.extend(left);
                    let mut rp = vec!["right".to_string()];
                    rp.extend(right);
                    let lhs = sem::new_this(id.loc, sem::new_chain_nullish(&lp));
                    let rhs = sem::new_this(id.loc, sem::new_chain_nullish(&rp));
                    exprs.push(sem::new_binary(id.loc, "==", lhs, rhs));
                }
                if exprs.is_empty() {
                    return sem::Expr::bad();
                }
                and_using_exprs(cond.loc, exprs)
            }
        }
    }

    fn group_by(
        &mut self,
        sch: &Rc<RefCell<SelectScope>>,
        input: &[ast::Expr],
        in_type: &Type,
    ) -> Vec<ExprLoc> {
        let mut out = Vec::new();
        for expr in input {
            let (e, typ);
            if let Some(colno) = is_ordinal(expr) {
                let ncols = sch.borrow().columns.len() as i64;
                if colno < 1 || colno > ncols {
                    self.error(
                        expr.loc(),
                        format!("position {colno} is not in select list"),
                    );
                    e = sem::Expr::bad();
                    typ = self.unknown();
                } else {
                    let save = sch.borrow().group_by_loc;
                    sch.borrow_mut().group_by_loc = Some(expr.loc());
                    let col = sch.borrow().columns[(colno - 1) as usize].clone();
                    if let Some(se) = col.sem_expr {
                        // If semExpr is set, the column refers to an expanded star
                        // expression - use this value.
                        e = se;
                        typ = col.typ.unwrap_or_else(|| self.unknown());
                    } else if col.lateral {
                        match self.resolve_lateral_column(sch, &col.name, in_type) {
                            Some((x, t)) => {
                                e = x;
                                typ = t;
                            }
                            None => {
                                // Go's resolveLateralColumn returns nil, nil here.
                                e = sem::Expr::bad();
                                typ = self.unknown();
                            }
                        }
                    } else {
                        let (x, t) = self.expr(&col.ast_expr, in_type);
                        e = x;
                        typ = t;
                    }
                    sch.borrow_mut().group_by_loc = save;
                }
            } else {
                let (x, t) = self.expr(expr, in_type);
                e = x;
                typ = t;
            }
            self.ck_group_key(expr.loc(), &typ);
            out.push(ExprLoc {
                loc: expr.loc(),
                expr: e,
                typ,
            });
        }
        out
    }

    pub fn resolve_ordinal_outer(
        &mut self,
        ts: &RelScope,
        n: Node,
        prefix: &str,
        col: i64,
    ) -> sem::Expr {
        match ts {
            RelScope::Select(s) => {
                let out = s.borrow().out.clone();
                match out {
                    Some(out) => self.resolve_ordinal_outer(&RelScope::Static(out), n, "out", col),
                    None => {
                        // Go dereferences a nil table here.
                        self.error(n, format!("column {col} is out of range"));
                        sem::Expr::bad()
                    }
                }
            }
            RelScope::Static(ts) => {
                if col < 1 || col > ts.width() as i64 {
                    self.error(n, format!("column {col} is out of range"));
                    return sem::Expr::bad();
                }
                let name = ts.fields()[(col - 1) as usize].name.clone();
                let path = if !prefix.is_empty() {
                    vec![prefix.to_string(), name]
                } else {
                    vec![name]
                };
                sem::new_this(n, sem::new_chain_nullish(&path))
            }
            _ => panic!("resolve_ordinal_outer on a non-table scope"),
        }
    }
}

fn maybe_sql_query_body(pipe: &ast::SQLPipe) -> Option<&ast::SQLQueryBody> {
    if pipe.body.len() == 1
        && let ast::Op::SQLOp(op) = &pipe.body[0]
    {
        return Some(&op.body);
    }
    None
}

/// Go's `applyAlias`.  An error comes back as the third element.
pub fn apply_alias(
    sctx: &Context,
    alias: Option<&ast::TableAlias>,
    t: RelScope,
    seq: Seq,
) -> (Seq, RelScope, Option<ScopeError>) {
    let Some(alias) = alias else {
        return (seq, t, None);
    };
    if t.is_bad() {
        return (seq, t, None);
    }
    if alias.columns.is_empty() {
        return (seq, add_table_alias(&t, &alias.name), None);
    }
    let st = match &t {
        RelScope::Static(st) => st,
        RelScope::Dynamic(d) => {
            let err = Some(d.untyped());
            return (seq, bad_rel(), err);
        }
        _ => unreachable!("an alias of a scope that isn't a table"),
    };
    match map_columns(
        sctx,
        st.typ.as_ref().expect("static table type"),
        alias,
        seq,
    ) {
        Ok((seq, table)) => (seq, RelScope::Static(table), None),
        // Go returns a nil seq and table with the error.
        Err(err) => (Seq::new(), bad_rel(), Some(err.into())),
    }
}

fn map_columns(
    sctx: &Context,
    input: &Type,
    alias: &ast::TableAlias,
    mut seq: Seq,
) -> Result<(Seq, Rc<StaticTable>), String> {
    let in_fields = input.fields().unwrap_or(&[]);
    if alias.columns.len() > in_fields.len() {
        return Err(format!(
            "cannot apply {} column aliases in table alias {} to table with {} columns",
            alias.columns.len(),
            super::scope::quote(&alias.name),
            in_fields.len()
        ));
    }
    let mut typ = input.clone();
    let out = ids_to_strings(&alias.columns);
    let same =
        in_fields.len() == out.len() && in_fields.iter().zip(&out).all(|(f, name)| &f.name == name);
    if !same {
        // Make a record expression...
        let mut elems = Vec::with_capacity(in_fields.len());
        let mut fields = Vec::with_capacity(in_fields.len());
        for k in 0..out.len() {
            elems.push(sem::RecordElem::Field(sem::FieldElem {
                node: alias.columns[k].loc,
                name: out[k].clone(),
                value: sem::new_this(
                    alias.columns[k].loc,
                    sem::new_chain_nullish(&[&in_fields[k].name]),
                ),
            }));
            fields.push(Field::new(out[k].clone(), in_fields[k].ty.clone()));
        }
        seq = values_expr(
            sem::Expr::Record(sem::RecordExpr {
                node: alias.loc,
                elems,
            }),
            seq,
        );
        typ = sctx.must_lookup_type_record(fields);
    }
    Ok((
        seq,
        Rc::new(StaticTable {
            table: alias.name.clone(),
            typ: Some(typ),
            ..StaticTable::default()
        }),
    ))
}

pub fn ids_to_strings(ids: &[ast::ID]) -> Vec<String> {
    ids.iter().map(|id| id.name.clone()).collect()
}

fn exprs_from_sort_exprs(input: &[ast::SortExpr]) -> Vec<ast::Expr> {
    input.iter().map(|e| e.expr.clone()).collect()
}

pub fn and_using_exprs(cond: Node, exprs: Vec<sem::Expr>) -> sem::Expr {
    let mut it = exprs.into_iter().rev();
    let mut e = it.next().expect("and_using_exprs");
    for x in it {
        e = sem::new_binary(cond, "and", x, e);
    }
    e
}

pub fn agg_tmp(k: usize) -> String {
    format!("t{k}")
}

pub fn group_tmp(k: usize) -> String {
    format!("k{k}")
}

pub fn is_ordinal(e: &ast::Expr) -> Option<i64> {
    if let ast::Expr::Primitive(p) = e
        && p.typ == "int64"
    {
        // Go's strconv.Atoi panics here on overflow; an out-of-range
        // ordinal is treated as an expression, which reports it.
        return p.text.parse::<i64>().ok();
    }
    None
}

fn dedup(scores: &mut HashMap<String, i64>, s: String) -> String {
    let Some(&score) = scores.get(&s) else {
        scores.insert(s.clone(), 0);
        return s;
    };
    let mut score = score;
    loop {
        score += 1;
        let s2 = format!("{s}_{score}");
        if !scores.contains_key(&s2) {
            scores.insert(s.clone(), score);
            scores.insert(s2.clone(), 0);
            return s2;
        }
    }
}

pub fn values_expr(e: sem::Expr, mut seq: Seq) -> Seq {
    seq.push(sem::new_values(e.node(), vec![e]));
    seq
}

fn wrap_this(n: Node, field: &str) -> sem::Expr {
    wrap_field(field, sem::new_this(n, Vec::new()))
}

fn wrap_field(field: &str, e: sem::Expr) -> sem::Expr {
    let n = e.node();
    sem::Expr::Record(sem::RecordExpr {
        node: n,
        elems: vec![sem::RecordElem::Field(sem::FieldElem {
            node: n,
            name: field.to_string(),
            value: e,
        })],
    })
}
