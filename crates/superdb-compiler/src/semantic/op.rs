//! Translating operators.
//!
//! Go: `compiler/semantic/op.go`.

// Go names some methods fromX that aren't constructors.
#![allow(clippy::wrong_self_convention)]

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use superdb::{Field, Type, Value};
use superdb_dag::{Nulls, Uuid, Which};

use super::astloc::{Located, assignments_loc};
use super::checker::PathType;
use super::evaluator::Val;
use super::schema::{RelScope, StaticTable, bad_rel};
use super::scope::{ConstDecl, Entry, Pragma, QueryDecl, Scope, Thunk, quote};
use super::sem::{self, Node, Seq};
use super::sql::{SqlCte, agg_tmp, and_using_exprs, apply_alias, is_ordinal};
use super::untyped::{Need, ScopeError};
use super::{MaterializedDef, OpDecl, Translator, bad_type, has_source, is_url};
use crate::ast::{self, Loc};
use crate::filetype::{self, Budget, FileType, Untyped};

/// An operator argument (Go's `opArgs` values).
#[derive(Clone)]
pub enum OpArgVal {
    Text(Arc<ast::ArgText>),
    Expr {
        arg: Arc<ast::ArgExpr>,
        expr: sem::Expr,
    },
}

pub type OpArgs = HashMap<String, OpArgVal>;

fn bad_seq() -> Seq {
    vec![sem::Op::bad()]
}

fn push(mut seq: Seq, op: sem::Op) -> Seq {
    seq.push(op);
    seq
}

/// The most scans that the files of a glob in SQL are divided among.  They
/// run at once, each with one of its files open at a time.
const MAX_GLOB_SCANS: usize = 16;

/// The files that match a glob in SQL, each a path and its format, and their
/// fused type or why it isn't known.
pub struct GlobFiles {
    files: Vec<(String, String)>,
    typ: Type,
    untyped: Option<Untyped>,
}

/// The error for a `from` that has input but would ignore it.
pub const UNUSED_INPUT: &str = "from operator doesn't use its input: remove the input (an earlier operator or a file argument) or use a subquery, e.g., join (from ...)";

impl Translator {
    pub fn seq(&mut self, input: &[ast::Op], typ: Type) -> (Seq, Type) {
        self.seq_after(input, Seq::new(), typ)
    }

    /// [`Translator::seq`] with the ops of `input` after those of `seq`.
    fn seq_after(&mut self, input: &[ast::Op], seq: Seq, typ: Type) -> (Seq, Type) {
        self.off_sql_rows(|t| t.seq_ops(input, seq, typ))
    }

    fn seq_ops(&mut self, input: &[ast::Op], mut seq: Seq, typ: Type) -> (Seq, Type) {
        let mut typ = typ;
        let mut input = input;
        // The input types of the run of wheres that ends seq.
        let mut wheres = Vec::new();
        while !input.is_empty() {
            if input.len() >= 2
                && let Some((s, t)) = self.parent_join(input, &seq, &typ)
            {
                seq = s;
                typ = t;
                input = &input[2..];
                continue;
            }
            if matches!(input[0], ast::Op::WhereOp(_)) {
                wheres.push(typ.clone());
            }
            let (s, t) = super::grow(|| self.sem_op(&input[0], std::mem::take(&mut seq), &typ));
            seq = s;
            typ = t;
            input = &input[1..];
            if !wheres.is_empty() && !matches!(input.first(), Some(ast::Op::WhereOp(_))) {
                self.semi_join(&mut seq, &std::mem::take(&mut wheres));
            }
        }
        (seq, typ)
    }

    /// Translates the body of an operator that follows `parent`.
    fn body_seq(&mut self, parent: &Seq, input: &[ast::Op], typ: Type) -> (Seq, Type) {
        let in_body = self.has_input(parent);
        self.with_in_body(in_body, |t| t.seq(input, typ))
    }

    /// Calls `f` with [`Translator::in_body`] set to `in_body`.
    pub fn with_in_body<R>(&mut self, in_body: bool, f: impl FnOnce(&mut Self) -> R) -> R {
        let save = std::mem::replace(&mut self.in_body, in_body);
        let out = f(self);
        self.in_body = save;
        out
    }

    /// Whether an op added to `seq` gets input other than the null that
    /// starts a query.
    fn has_input(&self, seq: &Seq) -> bool {
        self.in_body || !seq.is_empty()
    }

    fn parent_join(&mut self, input: &[ast::Op], seq: &Seq, in_type: &Type) -> Option<(Seq, Type)> {
        let ast::Op::JoinOp(join) = &input[1] else {
            return None;
        };
        let (seq, types) = match &input[0] {
            ast::Op::ForkOp(op) => self.fork_op(op, seq.clone(), in_type),
            ast::Op::SwitchOp(op) => self.switch_op(op, seq.clone(), in_type),
            _ => return None,
        };
        Some(self.join_op(join, seq, &types))
    }

    /// scanType returns the output type of a seq consisting of a scan or a fork of
    /// scans (e.g., the tables matched by a glob), fusing across fork paths.
    pub fn scan_type(&mut self, seq: &Seq) -> Type {
        if seq.len() != 1 {
            return self.unknown();
        }
        match &seq[0] {
            sem::Op::Bad(_) => bad_type(),
            sem::Op::TableScan(_)
            | sem::Op::FileScan(_)
            | sem::Op::HTTPScan(_)
            | sem::Op::Fork(_) => {
                let unknown = self.unknown();
                self.ck_op(&unknown, &seq[0])
            }
            _ => self.unknown(),
        }
    }

    /// Translates a `from` of `entity`.  `sql` is whether it's in a SQL
    /// FROM or JOIN, which needs the columns, rather than a pipe `from`.
    pub fn from_source(
        &mut self,
        entity: &ast::FromSource,
        args: &[ast::OpArg],
        seq: Seq,
        sql: bool,
    ) -> (Seq, Option<Type>, String) {
        match entity {
            ast::FromSource::GlobExpr(entity) => {
                if let Some(bad) = self.has_from_parent(entity.loc, &seq) {
                    return (bad, Some(bad_type()), String::new());
                }
                if self.env.is_attached() {
                    let re = super::functions::reglob(&entity.pattern);
                    let s = self.from_table_regexp(entity.loc, &re, &entity.pattern, "glob", args);
                    let typ = self.scan_type(&s);
                    return (s, Some(typ), String::new());
                }
                if sql {
                    return self.sql_file_glob(entity.loc, &entity.pattern, args);
                }
                let op = self.from_file_glob(entity.loc, &entity.pattern, args);
                (push(seq, op), Some(self.unknown()), String::new())
            }
            ast::FromSource::RegexpExpr(entity) => {
                if let Some(bad) = self.has_from_parent(entity.loc, &seq) {
                    return (bad, Some(bad_type()), String::new());
                }
                if !self.env.is_attached() {
                    self.error(
                        entity.loc,
                        "cannot use regular expression with from operator on local file system",
                    );
                    return (seq, Some(bad_type()), String::new());
                }
                let s = self.from_table_regexp(
                    entity.loc,
                    &entity.pattern,
                    &entity.pattern,
                    "regexp",
                    args,
                );
                let typ = self.scan_type(&s);
                (s, Some(typ), String::new())
            }
            ast::FromSource::Text(entity) => {
                if let Some((s, typ)) = self.lookup_query(&entity.text) {
                    if let Some(bad) = self.has_from_parent(entity.loc, &seq) {
                        return (bad, Some(bad_type()), String::new());
                    }
                    return (s, Some(typ), entity.text.clone());
                }
                if self.has_input(&seq) && is_url(&entity.text) {
                    if let Err(err) = parse_request_uri(&entity.text) {
                        self.error(entity.loc, err);
                        return (push(seq, sem::Op::bad()), Some(bad_type()), String::new());
                    }
                    let e = self.literal_string(entity.loc, &entity.text);
                    let s = self.robot_scan(entity.loc, e, true, args, seq);
                    return (s, Some(self.unknown()), String::new());
                }
                if let Some(bad) = self.has_from_parent(entity.loc, &seq) {
                    return (bad, Some(bad_type()), String::new());
                }
                let (op, def) = self.from_name(entity.loc, &entity.text, args, sql);
                if let sem::Op::FileScan(f) = &op {
                    let typ = f.typ.clone().unwrap_or_else(|| self.unknown());
                    return (push(seq, op), Some(typ), def);
                }
                let ops = vec![op];
                let typ = self.scan_type(&ops);
                (ops, Some(typ), def)
            }
            ast::FromSource::FromEval(entity) => {
                let (s, def) = self.from_fstring(entity, args, seq);
                (s, Some(self.unknown()), def)
            }
            ast::FromSource::DBMeta(entity) => {
                if let Some(bad) = self.has_from_parent(entity.loc, &seq) {
                    return (bad, Some(bad_type()), String::new());
                }
                (
                    vec![self.db_meta(entity)],
                    Some(self.unknown()),
                    String::new(),
                )
            }
        }
    }

    pub fn sql_table_expr(&mut self, e: &ast::SQLTableExpr, seq: Seq) -> (Seq, RelScope) {
        super::grow(|| self.sql_table_expr_inner(e, seq))
    }

    fn sql_table_expr_inner(&mut self, e: &ast::SQLTableExpr, seq: Seq) -> (Seq, RelScope) {
        match e {
            ast::SQLTableExpr::SQLFromItem(e) => {
                if let Some(ord) = &e.ordinality {
                    self.error(ord.loc, "WITH ORDINALITY clause is not yet supported");
                    return (seq, bad_rel());
                }
                let mut alias = e.alias.clone();
                match &e.input {
                    ast::SQLTableInput::FromItem(input) => {
                        let mut seq = seq;
                        let mut named = alias.is_some();
                        let table;
                        if let Some(c) = self.maybe_cte(&input.source) {
                            if let Some(bad) = self.has_from_parent(input.loc, &seq) {
                                return (bad, bad_rel());
                            }
                            if !input.args.is_empty() {
                                self.error(input.loc, "CTE cannot use operator arguments");
                                return (seq, bad_rel());
                            }
                            if alias.is_none() {
                                alias = Some(c.borrow().node.name.clone());
                            }
                            named = true;
                            let (s, tbl) = self.from_cte(input.loc, &c);
                            seq = s;
                            table = RelScope::Static(tbl);
                        } else {
                            if !matches!(input.source, ast::FromSource::FromEval(_))
                                && let Some(bad) = self.has_from_parent(e.loc, &seq)
                            {
                                return (bad, bad_rel());
                            }
                            let (s, typ, name) =
                                self.from_source(&input.source, &input.args, seq, true);
                            seq = s;
                            table = self.new_table_from_type(typ.as_ref(), &seq);
                            named |= self.is_declared_table(&input.source, &name);
                            if (!table.is_dynamic() || named) && alias.is_none() {
                                alias = Some(ast::TableAlias {
                                    name,
                                    columns: Vec::new(),
                                    loc: input.loc,
                                });
                            }
                        }
                        if table.is_bad() {
                            return (seq, bad_rel());
                        }
                        let (seq, table, err) = apply_alias(&self.sctx, alias.as_ref(), table, seq);
                        if let Some(err) = err {
                            self.alias_error(alias.as_ref(), &err);
                        }
                        if named {
                            return (seq, table.with_named());
                        }
                        (seq, table)
                    }
                    ast::SQLTableInput::SQLPipe(input) => {
                        let (seq, sch) = self.sql_from_pipe(input, seq);
                        let (seq, sch, err) = apply_alias(&self.sctx, alias.as_ref(), sch, seq);
                        if let Some(err) = err {
                            self.alias_error(alias.as_ref(), &err);
                        }
                        if alias.is_some() {
                            return (seq, sch.with_named());
                        }
                        (seq, sch)
                    }
                }
            }
            ast::SQLTableExpr::SQLJoin(e) => self.sql_join(e, seq),
            ast::SQLTableExpr::SQLCrossJoin(e) => self.sql_cross_join(e, seq),
        }
    }

    fn alias_error(&mut self, alias: Option<&ast::TableAlias>, err: &ScopeError) {
        let (name, loc) = alias.map_or(("", sem::NONE), |a| (&a.name, a.loc));
        self.scope_error(loc, Need::Aliases(name), err);
    }

    fn maybe_cte(&self, source: &ast::FromSource) -> Option<Rc<RefCell<SqlCte>>> {
        if let ast::FromSource::Text(text) = source {
            return self
                .scope
                .borrow()
                .ctes
                .get(&text.text.to_lowercase())
                .cloned();
        }
        None
    }

    /// Reports whether source, which gives its table the given name, is a named
    /// query, or a database table with the name of a declaration.
    fn is_declared_table(&self, source: &ast::FromSource, name: &str) -> bool {
        let ast::FromSource::Text(text) = source else {
            return false;
        };
        matches!(self.lookup_entry(&text.text), Some(Entry::QueryDecl(_)))
            || self.env.is_attached() && self.hides_table(name)
    }

    fn from_cte(&mut self, node: Loc, c: &Rc<RefCell<SqlCte>>) -> (Seq, Rc<StaticTable>) {
        {
            let cb = c.borrow();
            if let (Some(body), Some(table)) = (&cb.body, &cb.table) {
                return (shared_seq(body), table.clone());
            }
        }
        if self.cte_stack.iter().any(|x| Rc::ptr_eq(x, c)) {
            self.error(node, "recursive WITH relations not currently supported");
            return (bad_seq(), super::schema::bad_table());
        }
        self.cte_stack.push(c.clone());
        let (cnode, sql) = {
            let cb = c.borrow();
            (cb.node.clone(), cb.sql.clone())
        };
        let (body, scope) = self.swap_sql_scope(sql, false, |t| {
            t.with_in_body(false, |t| {
                t.sql_query_body(&cnode.body, &[], Seq::new(), None)
            })
        });
        let (mut body, table) = scope.end_scope(cnode.loc, body);
        if cnode.materialized {
            body = self.new_materialized_scan(cnode.loc, &cnode.name.name, body, table.typ.clone());
        }
        self.cte_stack.pop();
        let body = Rc::new(body);
        let mut cb = c.borrow_mut();
        cb.body = Some(body.clone());
        cb.table = Some(table.clone());
        (shared_seq(&body), table)
    }

    pub fn new_materialized_scan(
        &mut self,
        node: Node,
        name: &str,
        mut body: Seq,
        typ: Option<Type>,
    ) -> Seq {
        if !has_source(&body) {
            body.insert(0, sem::Op::NullScan(sem::NullScan { node: sem::NONE }));
        }
        self.materialized_defs.push(MaterializedDef {
            name: name.to_string(),
            body,
            typ,
            subquery: None,
        });
        vec![sem::Op::MaterializedScan(sem::MaterializedScan {
            node,
            tag: self.materialized_defs.len() - 1,
        })]
    }

    /// subqueryMaterializedScan is like newMaterializedScan for the body of a
    /// subquery expression except that it reuses an existing definition with an
    /// equal body.
    pub fn subquery_materialized_scan(
        &mut self,
        node: Node,
        explicit: bool,
        mut body: Seq,
        typ: Option<Type>,
    ) -> Seq {
        if !has_source(&body) {
            body.insert(0, sem::Op::NullScan(sem::NullScan { node: sem::NONE }));
        }
        let key = if explicit { Some(node) } else { None };
        for (tag, d) in self.materialized_defs.iter().enumerate() {
            if d.subquery == Some(key) && super::compare::eq_seq(&d.body, &body) {
                return vec![sem::Op::MaterializedScan(sem::MaterializedScan {
                    node,
                    tag,
                })];
            }
        }
        let seq = self.new_materialized_scan(node, "subquery", body, typ);
        self.materialized_defs.last_mut().expect("def").subquery = Some(key);
        seq
    }

    fn from_fstring(
        &mut self,
        entity: &ast::FromEval,
        args: &[ast::OpArg],
        seq: Seq,
    ) -> (Seq, String) {
        let unknown = self.unknown();
        let (expr, _) = self.fstring_expr(&entity.expr, &unknown);
        let has_input = self.has_input(&seq);
        if let Some(val) = self.maybe_eval(&expr, has_input)
            && !self.has_error(&val)
        {
            if has_input && val.is_string() && is_url(&val.as_string()) {
                return (
                    self.robot_scan(entity.loc, expr, true, args, seq),
                    String::new(),
                );
            }
            if let Some(bad) = self.has_from_parent(entity.loc, &seq) {
                return (bad, String::new());
            }
            return self.from_const(&val, entity, args);
        }
        (
            self.robot_scan(entity.loc, expr, false, args, seq),
            String::new(),
        )
    }

    /// robotScan appends to seq a robot scan that computes a path or URL from each
    /// value from seq with expr and reads it.  If expr is constant, it's an
    /// error unless one of the HTTP options depends on the value.
    fn robot_scan(
        &mut self,
        node: Node,
        expr: sem::Expr,
        is_const: bool,
        args: &[ast::OpArg],
        seq: Seq,
    ) -> Seq {
        let per_value = self.has_input(&seq);
        let unknown = self.unknown();
        let op_args = self.op_args_in(
            args,
            &unknown,
            &["delim", "format", "method", "body", "headers"],
        );
        let (mut format, _) = self.text_arg(&op_args, "format");
        if format.is_empty() {
            format = self.env.reader_format.clone();
        }
        let (delim, _) = self.delim_arg(&op_args, &format);
        let (method, loc) = self.method_arg(&op_args);
        if let Some(m) = &method
            && let Some(val) = self.maybe_eval(m, per_value)
            && !self.has_error(&val)
            && let Err(err) = super::evaluator::http_method(&val)
        {
            self.error(loc, err);
        }
        let (headers, loc) = self.expr_arg(&op_args, "headers");
        if let Some(h) = &headers
            && let Some(val) = self.maybe_eval(h, per_value)
            && !self.has_error(&val)
            && let Err(err) = super::evaluator::http_headers(&val)
        {
            self.error(loc, err);
        }
        let (body, loc) = self.expr_arg(&op_args, "body");
        if let Some(b) = &body
            && let Some(val) = self.maybe_eval(b, per_value)
            && !self.has_error(&val)
            && let Err(err) = super::evaluator::http_body(&val)
        {
            self.error(loc, err);
        }
        if is_const {
            let mut options = [&method, &headers, &body].into_iter().flatten();
            if options.all(|e| self.is_const(e))
                && let Some(bad) = self.has_from_parent(node, &seq)
            {
                return bad;
            }
        }
        push(
            seq,
            sem::Op::RobotScan(sem::RobotScan {
                node,
                expr,
                format,
                delim,
                method,
                headers,
                body,
            }),
        )
    }

    pub fn has_error(&self, val: &Val) -> bool {
        super::evaluator::has_error(val)
    }

    pub fn has_from_parent(&mut self, loc: Loc, seq: &Seq) -> Option<Seq> {
        if self.has_input(seq) {
            self.error(loc, UNUSED_INPUT);
            return Some(push(seq.clone(), sem::Op::bad()));
        }
        None
    }

    fn from_const(
        &mut self,
        val: &Val,
        entity: &ast::FromEval,
        args: &[ast::OpArg],
    ) -> (Seq, String) {
        if *val.typ.under() == Type::STRING {
            let (op, name) = self.from_named(entity.loc, &val.as_string(), args);
            return (vec![op], name);
        }
        let Some(vals) = val.elements(&self.sctx) else {
            self.error(
                entity.expr.loc,
                format!(
                    "from expression requires a string but encountered {}",
                    val.format()
                ),
            );
            return (bad_seq(), String::new());
        };
        let mut names = Vec::new();
        for v in &vals {
            if !super::checker::has_string(&v.typ) {
                self.error(
                    entity.expr.loc,
                    format!(
                        "from expression requires a string but encountered {}",
                        v.format()
                    ),
                );
                return (bad_seq(), String::new());
            }
            names.push(v.as_string());
        }
        if names.len() == 1 {
            let (op, _) = self.from_named(entity.loc, &names[0], args);
            return (vec![op], names[0].clone());
        }
        let mut paths = Vec::new();
        for name in &names {
            let (op, _) = self.from_named(entity.loc, name, args);
            paths.push(vec![op]);
        }
        (
            vec![sem::Op::Fork(sem::ForkOp {
                node: sem::NONE,
                paths,
            })],
            String::new(),
        )
    }

    /// [`Translator::from_name`] for a name that an expression gives.
    fn from_named(&mut self, node: Node, name: &str, args: &[ast::OpArg]) -> (sem::Op, String) {
        let (mut op, name) = self.from_name(node, name, args, false);
        if let sem::Op::FileScan(f) = &mut op {
            f.untyped = match f.untyped.take() {
                None => Some(Untyped::Expr { sql: true }),
                Some(Untyped::Pipe { sql }) => Some(Untyped::Expr { sql }),
                untyped => untyped,
            };
        }
        (op, name)
    }

    fn from_name(
        &mut self,
        node: Node,
        name: &str,
        args: &[ast::OpArg],
        sql: bool,
    ) -> (sem::Op, String) {
        if is_url(name) {
            return (self.from_url(node, name, args), String::new());
        }
        let prefix = table_name(name);
        if self.env.is_attached() {
            return (self.table(node, name, args), prefix);
        }
        (self.file(node, name, args, sql), prefix)
    }

    /// Go's `fromTableRegexp`: a fork of scans of the tables whose names
    /// match `re` (`orig` as written, a `which`).
    fn from_table_regexp(
        &mut self,
        node: Loc,
        re: &str,
        orig: &str,
        which: &str,
        args: &[ast::OpArg],
    ) -> Seq {
        let names = match self.match_tables(re, orig, which) {
            Ok(names) => names,
            Err(err) => {
                self.error(node, err);
                return vec![sem::Op::bad()];
            }
        };
        let paths = names
            .iter()
            .map(|name| vec![self.table(node, name, args)])
            .collect();
        vec![sem::Op::Fork(sem::ForkOp {
            node: sem::NONE,
            paths,
        })]
    }

    /// Go's `matchTables`.  The tables are in name order (Go's are in
    /// map order; see port/DIVERGENCES.md).
    fn match_tables(&self, pattern: &str, orig: &str, which: &str) -> Result<Vec<String>, String> {
        let re = superdb_regexp::Regexp::compile(pattern).map_err(|e| e.to_string())?;
        let mut matches: Vec<String> = self
            .env
            .list_tables()?
            .into_iter()
            .filter(|name| re.is_match(name))
            .collect();
        matches.sort();
        if matches.is_empty() {
            return Err(format!("{orig}: table matching {which} not found"));
        }
        Ok(matches)
    }

    /// Go's `table`: a scan of table `name` (or of its metadata).
    fn table(&mut self, node: Loc, name: &str, args: &[ast::OpArg]) -> sem::Op {
        let op_args = self.op_args(args, &["commit", "meta", "tap"]);
        let table_id = match self.env.table_id(name) {
            Ok(id) => id,
            Err(err) => {
                self.error(node, err);
                return sem::Op::bad();
            }
        };
        let mut commit_id = Uuid::default();
        let (commit, commit_loc) = self.text_arg(&op_args, "commit");
        if !commit.is_empty() {
            match Uuid::parse_id(&commit) {
                Some(id) => commit_id = id,
                None => match self.commit_object(table_id, &commit) {
                    Ok(id) => commit_id = id,
                    Err(err) => {
                        self.error(commit_loc, err);
                        return sem::Op::bad();
                    }
                },
            }
        }
        let (meta, meta_loc) = self.text_arg(&op_args, "meta");
        if !meta.is_empty() {
            if matches!(meta.as_str(), "log" | "objects" | "partitions" | "rawlog") {
                if commit_id == Uuid::default() {
                    match self.commit_object(table_id, "main") {
                        Ok(id) => commit_id = id,
                        Err(err) => {
                            self.error(meta_loc, err);
                            return sem::Op::bad();
                        }
                    }
                }
                let (tap, _) = self.text_arg(&op_args, "tap");
                return sem::Op::CommitMetaScan(sem::CommitMetaScan {
                    node,
                    table: table_id,
                    commit: commit_id,
                    meta,
                    tap: !tap.is_empty(),
                });
            }
            if meta == "branches" {
                return sem::Op::TableMetaScan(sem::TableMetaScan {
                    node,
                    id: table_id,
                    meta,
                });
            }
            self.error(meta_loc, format!("unknown metadata type {}", quote(&meta)));
            return sem::Op::bad();
        }
        if commit_id == Uuid::default() {
            // This trick here allows us to default to the main branch when
            // there is a "from table" operator with no meta query or commit
            // object.
            match self.commit_object(table_id, "main") {
                Ok(id) => commit_id = id,
                Err(err) => {
                    self.error(node, err);
                    return sem::Op::bad();
                }
            }
        }
        let typ = self.table_type(node, table_id, commit_id);
        sem::Op::TableScan(sem::TableScan {
            node,
            id: table_id,
            commit: commit_id,
            typ: Some(typ),
        })
    }

    /// Go's `tableType`: the fused type of the table's data objects at
    /// `commit`, which the database computes from the commit snapshot
    /// without reading any data, or unknown in dynamic mode or when the
    /// type can't be determined statically (e.g., an empty table).
    pub fn table_type(&mut self, node: impl Located, table: Uuid, commit: Uuid) -> Type {
        if self.env.dynamic {
            return self.unknown();
        }
        match self.row_type(table, commit) {
            Ok(Some(typ)) => typ,
            Ok(None) => self.unknown(),
            Err(err) => {
                self.error(node, err);
                bad_type()
            }
        }
    }

    fn file(&mut self, n: Node, name: &str, args: &[ast::OpArg], sql: bool) -> sem::Op {
        let op_args = self.op_args(args, &["delim", "format"]);
        let (mut format, _) = self.text_arg(&op_args, "format");
        if format.is_empty() {
            format = self.file_format(name);
        }
        let (delim, ok) = self.delim_arg(&op_args, &format);
        if !ok {
            return sem::Op::bad();
        }
        let mut budget = sql.then(Budget::default);
        let (typ, untyped) = match self.file_type(name, &format, &delim, budget.as_mut()) {
            Ok(t) => t,
            Err(err) => {
                self.error(n, err);
                (super::bad_type(), None)
            }
        };
        sem::Op::FileScan(sem::FileScan {
            node: n,
            typ: Some(typ),
            paths: vec![name.to_string()],
            formats: vec![format],
            delim,
            untyped,
        })
    }

    pub fn file_format(&self, name: &str) -> String {
        if !self.env.reader_format.is_empty() {
            return self.env.reader_format.clone();
        }
        let f = read_format_from_path(name);
        if !f.is_empty() {
            return f;
        }
        self.env.default_format.clone()
    }

    /// Go's `fileType` and `Environment.FileType`: the fused type of a
    /// file, or the unknown type and why it's unknown if it's dynamically
    /// typed (as every file is with `dynamic` or without a file typer).
    fn file_type(
        &mut self,
        path: &str,
        format: &str,
        delim: &str,
        sql: Option<&mut Budget>,
    ) -> Result<(Type, Option<Untyped>), String> {
        let typ = match &self.env.file_typer {
            Some(typer) if !self.env.dynamic => {
                let key = (path.to_string(), format.to_string(), delim.to_string());
                match self.file_types.get(&key).filter(|_| sql.is_some()) {
                    Some(typ) => typ.clone()?,
                    None => {
                        let cache = sql.is_some();
                        let typ = typer.0.file_type(&self.sctx, path, format, delim, sql);
                        // These say nothing of the file by itself.
                        let together = matches!(
                            typ,
                            Ok(FileType::Unknown(
                                Untyped::BigTogether(_) | Untyped::ComplexTogether
                            ))
                        );
                        if cache && !together {
                            self.file_types.insert(key, typ.clone());
                        }
                        typ?
                    }
                }
            }
            _ if self.env.dynamic => FileType::Unknown(Untyped::Dynamic),
            _ => FileType::Unknown(Untyped::NoTyper),
        };
        Ok(match typ {
            FileType::Known(typ) => (typ, None),
            FileType::Scanned(typ) => {
                self.scanned = true;
                (typ, None)
            }
            FileType::Unknown(why) => (self.unknown(), Some(why)),
        })
    }

    /// The files that match `pattern`, or none after an error.
    fn glob_names(&mut self, glob_loc: Loc, pattern: &str) -> Option<Vec<String>> {
        match go_glob(pattern) {
            Ok(names) if names.is_empty() => {
                self.error(glob_loc, "no file names match glob pattern");
                None
            }
            Ok(names) => Some(names),
            Err(err) => {
                self.error(glob_loc, err);
                None
            }
        }
    }

    /// A scan of the files that a glob in a SQL FROM matches, as one table,
    /// with the table's type and default alias.
    fn sql_file_glob(
        &mut self,
        n: Node,
        pattern: &str,
        args: &[ast::OpArg],
    ) -> (Seq, Option<Type>, String) {
        let bad = || (bad_seq(), Some(bad_type()), String::new());
        let op_args = self.op_args(args, &["delim", "format"]);
        let (format, _) = self.text_arg(&op_args, "format");
        let (delim, ok) = self.delim_arg(&op_args, &format);
        if !ok {
            return bad();
        }
        let key = (pattern.to_string(), format.clone(), delim.clone());
        if !self.globs.contains_key(&key) {
            let Some(names) = self.glob_names(n, pattern) else {
                return bad();
            };
            if let [name] = names.as_slice() {
                let op = self.file(n, name, args, true);
                let sem::Op::FileScan(f) = &op else {
                    return bad();
                };
                let typ = f.typ.clone();
                return (vec![op], typ, table_name(name));
            }
            let mut files = Vec::new();
            for name in names {
                let format = match format.as_str() {
                    "" => self.file_format(&name),
                    _ => format.clone(),
                };
                if !self.delim_arg(&op_args, &format).1 {
                    return bad();
                }
                files.push((name, format));
            }
            if !files.iter().all(is_empty_file) {
                files.retain(|f| !is_empty_file(f));
            }
            let (typ, untyped) = match self.glob_type(pattern, &files, &delim) {
                Ok(t) => t,
                Err(err) => {
                    self.error(n, err);
                    return bad();
                }
            };
            let glob = GlobFiles {
                files,
                typ,
                untyped,
            };
            self.globs.insert(key.clone(), glob);
        }
        let glob = &self.globs[&key];
        let scans = glob.files.len().min(MAX_GLOB_SCANS);
        let paths = (0..scans).map(|i| {
            let files = glob.files.iter().skip(i).step_by(scans).cloned();
            let (paths, formats) = files.unzip();
            vec![sem::Op::FileScan(sem::FileScan {
                node: n,
                typ: Some(glob.typ.clone()),
                paths,
                formats,
                delim: delim.clone(),
                untyped: glob.untyped.clone(),
            })]
        });
        let fork = sem::ForkOp {
            node: sem::NONE,
            paths: paths.collect(),
        };
        // A merge without expressions combines the scans, or a join would take
        // each of them for one of its inputs.
        let merge = sem::MergeOp {
            node: sem::NONE,
            exprs: Vec::new(),
        };
        let seq = vec![sem::Op::Fork(fork), sem::Op::Merge(merge)];
        (seq, Some(glob.typ.clone()), String::new())
    }

    /// The fused type of `files`, each a path and its format, that match
    /// `pattern`, or the unknown type and why it isn't known.
    fn glob_type(
        &mut self,
        pattern: &str,
        files: &[(String, String)],
        delim: &str,
    ) -> Result<(Type, Option<Untyped>), String> {
        let limited = !self.env.static_;
        let mut budget = Budget::default();
        let limit = budget.limits.bytes;
        let in_glob = |name: &str, why| {
            let (name, why) = (name.to_string(), Box::new(why));
            Ok((Type::ANY, Some(Untyped::InGlob { name, why })))
        };
        if limited && self.env.file_typer.is_some() && !self.env.dynamic {
            // Don't read any of the files if they're too big together.
            let mut total = 0;
            for (path, format) in files {
                if format == "json" && !path.ends_with(".gz") {
                    let size = std::fs::metadata(path).map_or(0, |m| m.len());
                    if size > limit {
                        let gzipped = false;
                        return in_glob(path, Untyped::Big { size, gzipped });
                    }
                    total += size;
                }
            }
            if total > limit {
                return in_glob(pattern, Untyped::BigTogether(Some(total)));
            }
        }
        let mut types = Vec::new();
        for (path, format) in files {
            match self.file_type(path, format, delim, Some(&mut budget)) {
                Ok((typ, None)) => types.push(typ),
                Ok((typ, Some(why @ (Untyped::Dynamic | Untyped::NoTyper)))) => {
                    return Ok((typ, Some(why)));
                }
                Ok((_, Some(why @ (Untyped::BigTogether(_) | Untyped::ComplexTogether)))) => {
                    return in_glob(pattern, why);
                }
                Ok((_, Some(Untyped::Empty))) => {}
                Ok((_, Some(why))) => return in_glob(path, why),
                Err(err) if err.contains(path) => return Err(err),
                Err(err) => return Err(format!("{path}: {err}")),
            }
        }
        if types.is_empty() {
            return in_glob(pattern, Untyped::Empty);
        }
        match filetype::fuse_files(&self.sctx, &types, limited)? {
            Some(typ) => Ok((typ, None)),
            None => in_glob(pattern, Untyped::ComplexTogether),
        }
    }

    fn from_file_glob(&mut self, glob_loc: Loc, pattern: &str, args: &[ast::OpArg]) -> sem::Op {
        let Some(names) = self.glob_names(glob_loc, pattern) else {
            return sem::Op::bad();
        };
        if names.len() == 1 {
            return self.glob_file(glob_loc, pattern, &names[0], args);
        }
        let mut paths = Vec::new();
        for name in &names {
            paths.push(vec![self.glob_file(glob_loc, pattern, name, args)]);
        }
        sem::Op::Fork(sem::ForkOp {
            node: sem::NONE,
            paths,
        })
    }

    fn glob_file(&mut self, n: Node, pattern: &str, name: &str, args: &[ast::OpArg]) -> sem::Op {
        let mut op = self.file(n, name, args, false);
        if let sem::Op::FileScan(f) = &mut op {
            f.untyped = Some(Untyped::Glob(pattern.to_string()));
        }
        op
    }

    /// httpArgs resolves the HTTP options (format, method, body, headers) in
    /// opArgs for a constant URL, whose method, headers, and body expressions must
    /// be compile-time constants.
    fn http_args(
        &mut self,
        op_args: &OpArgs,
    ) -> (
        String,
        String,
        String,
        Option<BTreeMap<String, Vec<String>>>,
    ) {
        let (format, _) = self.text_arg(op_args, "format");
        let mut method = String::new();
        let mut body = String::new();
        let mut headers = None;
        if let (Some(e), loc) = self.method_arg(op_args)
            && let Some(val) = self.must_eval(&e)
        {
            match super::evaluator::http_method(&val) {
                Ok(m) => method = m,
                Err(err) => self.error(loc, err),
            }
        }
        if let (Some(e), loc) = self.expr_arg(op_args, "headers")
            && let Some(val) = self.must_eval(&e)
        {
            match super::evaluator::http_headers(&val) {
                Ok(h) => headers = h,
                Err(err) => self.error(loc, err),
            }
        }
        if let (Some(e), loc) = self.expr_arg(op_args, "body")
            && let Some(val) = self.must_eval(&e)
        {
            match super::evaluator::http_body(&val) {
                Ok(b) => body = String::from_utf8_lossy(&b.unwrap_or_default()).into_owned(),
                Err(err) => self.error(loc, err),
            }
        }
        (format, method, body, headers)
    }

    /// methodArg returns the method argument as an expression or nil if it's absent
    /// or GET.
    fn method_arg(&mut self, o: &OpArgs) -> (Option<sem::Expr>, Loc) {
        match o.get("method") {
            Some(OpArgVal::Text(arg)) => {
                if arg.value.text.eq_ignore_ascii_case("GET") {
                    return (None, arg.loc);
                }
                (Some(self.literal_string(arg.loc, &arg.value.text)), arg.loc)
            }
            Some(OpArgVal::Expr { arg, expr }) => (Some(expr.clone()), arg.loc),
            None => (None, Loc::default()),
        }
    }

    /// delimArg returns the CSV field delimiter given by the delim argument in o
    /// or the empty string if there isn't one.
    fn delim_arg(&mut self, o: &OpArgs, format: &str) -> (String, bool) {
        if !o.contains_key("delim") {
            return (String::new(), true);
        }
        let (delim, loc) = self.text_arg(o, "delim");
        if delim.len() != 1 {
            self.error(loc, "delim must be a single ASCII character");
            return (String::new(), false);
        }
        if delim.contains(['"', '\r', '\n', '\0']) {
            self.error(
                loc,
                "delim cannot be a double quote, carriage return, newline, or NUL",
            );
            return (String::new(), false);
        }
        if !format.is_empty() && format != "csv" {
            self.error(loc, "delim requires format csv");
            return (String::new(), false);
        }
        (delim, true)
    }

    fn from_url(&mut self, url_loc: Node, u: &str, args: &[ast::OpArg]) -> sem::Op {
        if let Err(err) = parse_request_uri(u) {
            self.error(url_loc, err);
            return sem::Op::bad();
        }
        let op_args = self.op_args(args, &["delim", "format", "method", "body", "headers"]);
        let (mut format, method, body, headers) = self.http_args(&op_args);
        if format.is_empty() {
            format = read_format_from_path(u);
        }
        let (delim, ok) = self.delim_arg(&op_args, &format);
        if !ok {
            return sem::Op::bad();
        }
        let mut scan = sem::HTTPScan {
            node: url_loc,
            typ: None,
            url: u.to_string(),
            format,
            delim,
            method,
            headers,
            body,
            untyped: None,
        };
        if scan.is_plain_get() {
            // A plain GET is read like any other input, so it can be
            // statically typed (see anyio.Source).
            let (typ, untyped) = match self.file_type(u, &scan.format, &scan.delim, None) {
                Ok(t) => t,
                Err(err) => {
                    self.error(url_loc, err);
                    (super::bad_type(), None)
                }
            };
            scan.typ = Some(typ);
            scan.untyped = untyped;
        }
        sem::Op::HTTPScan(scan)
    }

    pub fn sort_expr(
        &mut self,
        sch: Option<&RelScope>,
        s: &ast::SortExpr,
        reverse: bool,
        in_type: &Type,
    ) -> sem::SortExpr {
        let e = match sch {
            Some(ts @ (RelScope::Select(_) | RelScope::Static(_))) => {
                if let Some(colno) = is_ordinal(&s.expr) {
                    self.resolve_ordinal_outer(ts, s.expr.loc(), "", colno)
                } else if let RelScope::Select(sel) = ts {
                    self.grouped_expr(sel, &s.expr, in_type)
                        .map(|x| x.0)
                        .unwrap_or_else(sem::Expr::bad)
                } else {
                    self.expr(&s.expr, in_type).0
                }
            }
            _ => self.expr(&s.expr, in_type).0,
        };
        let mut o = Which::Asc;
        if let Some(order) = &s.order {
            match order.name.to_lowercase().as_str() {
                "asc" => o = Which::Asc,
                "desc" => o = Which::Desc,
                _ => {
                    // Go's order.Parse returns "" (an invalid order) on error.
                    self.error(order.loc, format!("unknown order: {}", order.name));
                }
            }
        }
        if reverse {
            o = match o {
                Which::Asc => Which::Desc,
                Which::Desc => Which::Asc,
            };
        }
        let mut n = Nulls::Last;
        if let Some(nulls) = &s.nulls {
            match nulls.name.to_lowercase().as_str() {
                "first" => n = Nulls::First,
                "last" => n = Nulls::Last,
                _ => self.error(
                    nulls.loc,
                    format!("unknown nulls position {}", quote(&nulls.name)),
                ),
            }
        }
        sem::SortExpr {
            node: s.loc,
            expr: e,
            order: o,
            nulls: n,
        }
    }

    fn db_meta(&mut self, entity: &ast::DBMeta) -> sem::Op {
        let meta = &entity.meta.text;
        if !matches!(meta.as_str(), "branches" | "tables") {
            self.error(
                entity.loc,
                format!(
                    "unknown database metadata type {} in from operator",
                    quote(meta)
                ),
            );
            return sem::Op::bad();
        }
        sem::Op::DBMetaScan(sem::DBMetaScan {
            node: entity.loc,
            meta: meta.clone(),
        })
    }

    fn delete_scan(&mut self, op: &ast::Delete) -> sem::Op {
        if !self.env.is_attached() {
            self.error(op.loc, "deletion requires database");
            return sem::Op::bad();
        }
        let table_id = match self.env.table_id(&op.table) {
            Ok(id) => id,
            Err(err) => {
                self.error(op.loc, err);
                return sem::Op::bad();
            }
        };
        let mut commit_id = Uuid::default();
        if !op.branch.is_empty() {
            match Uuid::parse_id(&op.branch) {
                Some(id) => commit_id = id,
                None => match self.commit_object(table_id, &op.branch) {
                    Ok(id) => commit_id = id,
                    Err(err) => {
                        self.error(op.loc, err);
                        return sem::Op::bad();
                    }
                },
            }
        }
        sem::Op::DeleteScan(sem::DeleteScan {
            node: op.loc,
            id: table_id,
            commit: commit_id,
        })
    }

    fn scope_op(&mut self, op: &ast::ScopeOp, parent: Seq, in_type: &Type) -> (Seq, Type) {
        self.scope = Scope::new(Some(self.scope.clone()));
        self.decls(&op.decls);
        let out = self.seq_after(&op.body, parent, in_type.clone());
        self.exit_scope();
        out
    }
}

/// Go's `url.ParseRequestURI`, for the errors it reports on the URLs that
/// reach it here (which begin with http:// or https://).
pub fn parse_request_uri(u: &str) -> Result<(), String> {
    if u.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!(
            "parse {}: net/url: invalid control character in URL",
            quote(u)
        ));
    }
    Ok(())
}

/// Go's `filepath.Base`.
pub fn go_base(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let p = path.trim_end_matches('/');
    if p.is_empty() {
        return "/".into();
    }
    p.rsplit('/').next().unwrap_or(p).to_string()
}

/// Whether a file, a path and its format, is of no bytes and so has no values.
/// A Parquet or Arrow file always has some bytes, so an empty one is damaged,
/// and reading it is an error.
fn is_empty_file((path, format): &(String, String)) -> bool {
    !matches!(format.as_str(), "parquet" | "arrows")
        && std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == 0)
}

/// The default alias of the table or file `name`.
fn table_name(name: &str) -> String {
    go_base(name).split('.').next().unwrap_or("").to_string()
}

/// Go's `anyio.ReadFormatFromPath` (see `superdb_sio::anyio`).
pub fn read_format_from_path(path: &str) -> String {
    superdb_sio::anyio::read_format_from_path(path).to_string()
}

/// Go's `filepath.Glob`.
pub fn go_glob(pattern: &str) -> Result<Vec<String>, String> {
    // Check the pattern's syntax as Go does.
    go_match(pattern, "")?;
    if !has_meta(pattern) {
        if std::fs::symlink_metadata(pattern).is_ok() {
            return Ok(vec![pattern.to_string()]);
        }
        return Ok(Vec::new());
    }
    let (dir, file) = match pattern.rfind('/') {
        Some(i) => (&pattern[..i + 1], &pattern[i + 1..]),
        None => ("", pattern),
    };
    let dir = clean_glob_dir(dir);
    let dirs = if has_meta(&dir) {
        go_glob(&dir)?
    } else {
        vec![dir.clone()]
    };
    let mut out = Vec::new();
    for d in dirs {
        let read_dir = if d.is_empty() { "." } else { d.as_str() };
        let Ok(entries) = std::fs::read_dir(read_dir) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for n in names {
            if go_match(file, &n)? {
                out.push(if d.is_empty() {
                    n
                } else if d.ends_with('/') {
                    format!("{d}{n}")
                } else {
                    format!("{d}/{n}")
                });
            }
        }
    }
    Ok(out)
}

fn clean_glob_dir(dir: &str) -> String {
    if dir.is_empty() {
        return String::new();
    }
    if dir == "/" {
        return "/".into();
    }
    dir.trim_end_matches('/').to_string()
}

fn has_meta(path: &str) -> bool {
    path.contains(['*', '?', '[', '\\'])
}

/// Go's `filepath.Match`.
pub fn go_match(pattern: &str, name: &str) -> Result<bool, String> {
    const BAD: &str = "syntax error in pattern";
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = name.chars().collect();
    fn class(p: &[char], mut i: usize, c: char) -> Result<(bool, usize), &'static str> {
        // i points after '['
        let mut negated = false;
        if i < p.len() && p[i] == '^' {
            negated = true;
            i += 1;
        }
        let mut matched = false;
        let mut n = 0;
        loop {
            if i < p.len() && p[i] == ']' && n > 0 {
                i += 1;
                break;
            }
            let (lo, ni) = esc(p, i)?;
            i = ni;
            let mut hi = lo;
            if i < p.len() && p[i] == '-' {
                let (h, ni) = esc(p, i + 1)?;
                hi = h;
                i = ni;
            }
            if lo <= c && c <= hi {
                matched = true;
            }
            n += 1;
        }
        Ok((matched != negated, i))
    }
    fn esc(p: &[char], i: usize) -> Result<(char, usize), &'static str> {
        if i >= p.len() || p[i] == '-' || p[i] == ']' {
            return Err("syntax error in pattern");
        }
        if p[i] == '\\' {
            if i + 1 >= p.len() {
                return Err("syntax error in pattern");
            }
            return Ok((p[i + 1], i + 2));
        }
        Ok((p[i], i + 1))
    }
    // Validate the whole pattern first (Go reports bad patterns even when
    // the match fails early only in some cases; checking up front is
    // stricter but matches for the patterns that reach here).
    let mut i = 0;
    while i < p.len() {
        match p[i] {
            '[' => match class(&p, i + 1, '\0') {
                Ok((_, ni)) => i = ni,
                Err(_) => return Err(BAD.into()),
            },
            '\\' => {
                if i + 1 >= p.len() {
                    return Err(BAD.into());
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    fn m(p: &[char], s: &[char]) -> Result<bool, &'static str> {
        if p.is_empty() {
            return Ok(s.is_empty());
        }
        match p[0] {
            '*' => {
                for k in 0..=s.len() {
                    if s[..k].contains(&'/') {
                        break;
                    }
                    if m(&p[1..], &s[k..])? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            '?' => {
                if s.is_empty() || s[0] == '/' {
                    return Ok(false);
                }
                m(&p[1..], &s[1..])
            }
            '[' => {
                if s.is_empty() || s[0] == '/' {
                    return Ok(false);
                }
                let (ok, ni) = class(p, 1, s[0])?;
                if !ok {
                    return Ok(false);
                }
                m(&p[ni..], &s[1..])
            }
            '\\' => {
                if s.is_empty() || s[0] != p[1] {
                    return Ok(false);
                }
                m(&p[2..], &s[1..])
            }
            c => {
                if s.is_empty() || s[0] != c {
                    return Ok(false);
                }
                m(&p[1..], &s[1..])
            }
        }
    }
    m(&p, &s).map_err(|e| e.to_string())
}

impl Translator {
    pub fn literal_string(&self, n: Node, s: &str) -> sem::Expr {
        sem::new_literal(
            n,
            &Value::String(s.to_string()),
            &Type::STRING,
            Some(&self.defs),
        )
    }

    /// semOp does a semantic analysis on a flowgraph to an
    /// intermediate representation that can be compiled into the runtime
    /// object.
    pub fn sem_op(&mut self, o: &ast::Op, seq: Seq, in_type: &Type) -> (Seq, Type) {
        // Past the limit, the rest of the query isn't translated (and so
        // can't be run at compile time), which keeps it short.
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        {
            self.ops += 1;
            if self.ops > super::MAX_OPS {
                if self.ops == super::MAX_OPS + 1 {
                    let msg = format!("query has too many operators (over {})", super::MAX_OPS);
                    self.error(o, msg);
                }
                return (seq, self.unknown());
            }
        }
        match o {
            ast::Op::SQLOp(o) => {
                let (seq, sch) = self.sql_query_body(&o.body, &[], seq, Some(in_type));
                let (seq, scope) = sch.end_scope(o.body.loc(), seq);
                let typ = if !scope.bad {
                    scope.typ.clone().unwrap_or_else(|| self.unknown())
                } else {
                    self.unknown()
                };
                (seq, typ)
            }
            ast::Op::FileScan(o) => {
                // The scan's type is a type of the data model (the fused type of
                // the files) rather than a type checker type.
                let mut fuser = Some(superdb::Fuser::new(&self.sctx));
                let mut paths = o.paths.clone();
                let mut formats = Vec::new();
                let mut untyped = None;
                let mut empty = false;
                for p in paths.iter_mut() {
                    if p == "-" {
                        *p = "stdio:stdin".into();
                    }
                    let format = self.file_format(p);
                    formats.push(format.clone());
                    // An untyped file fuses as unknown (any).  Go stops
                    // at the first file it can't type because of an error,
                    // leaving the formats of the files after it out.
                    match self.file_type(p, &format, "", None) {
                        Ok((t, why)) => {
                            // An empty file is a reason only if no other
                            // file has one.
                            empty |= matches!(why, Some(Untyped::Empty));
                            if matches!(untyped, None | Some(Untyped::Empty)) {
                                untyped = why.or(untyped);
                            }
                            if let Some(f) = &mut fuser {
                                let _ = f.fuse(&t);
                            }
                        }
                        Err(err) => {
                            self.reporter.add_error_at(&format!("{p}: {err}"), -1, -1);
                            fuser = None;
                            break;
                        }
                    }
                }
                untyped = match untyped {
                    Some(Untyped::Pipe { sql }) => Some(Untyped::Argument {
                        sql: sql && paths.len() == 1,
                        static_: !empty,
                    }),
                    Some(Untyped::Big { .. } | Untyped::Once) if paths.len() > 1 => {
                        Some(Untyped::Argument {
                            sql: false,
                            static_: !empty,
                        })
                    }
                    untyped => untyped,
                };
                let typ = match fuser.as_mut().and_then(|f| f.fused_type()) {
                    Some(t) => t,
                    None if fuser.is_some() => Type::NULL,
                    None => self.unknown(),
                };
                (
                    push(
                        seq,
                        sem::Op::FileScan(sem::FileScan {
                            node: o.loc,
                            typ: Some(typ.clone()),
                            paths,
                            formats,
                            delim: String::new(),
                            untyped,
                        }),
                    ),
                    typ,
                )
            }
            ast::Op::FromOp(o) => {
                let (seq, typ, _) = self.from_source(&o.item.source, &o.item.args, seq, false);
                (seq, typ.unwrap_or_else(|| self.unknown()))
            }
            ast::Op::Delete(o) => {
                if !seq.is_empty() {
                    panic!("analyzer.SemOp: delete scan cannot have parent in AST");
                }
                (vec![self.delete_scan(o)], self.unknown())
            }
            ast::Op::AggregateOp(o) => {
                let (keys, mut key_paths) = self.assignments(&o.keys, in_type);
                self.check_static_assignment(&o.keys, &keys);
                for (path, key) in key_paths.iter_mut().zip(&o.keys) {
                    let typ = path.typ.clone();
                    self.ck_group_key(key.rhs.loc(), &typ);
                    path.typ = self.ck_unwrap_options(&typ);
                }
                if keys.is_empty()
                    && o.aggs.len() == 1
                    && let Some(out) = self.singleton_agg(&o.aggs[0], seq.clone(), in_type)
                {
                    return out;
                }
                if keys.len() == 1
                    && o.aggs.is_empty()
                    && let Some(out) = self.singleton_key(&o.keys[0], seq.clone(), in_type)
                {
                    return out;
                }
                // An output may refer to the keys by their output names, so it's
                // checked against the input with the keys put into it, while the
                // arguments of its aggregate functions are checked against the
                // input (see aggFunc).
                let save_arg_type = self.agg_arg_type.replace(in_type.clone());
                let put_type = self.ck_put_paths(in_type, &key_paths);
                let (aggs, agg_paths) = self.assignments(&o.aggs, &put_type);
                self.agg_arg_type = save_arg_type;
                self.check_static_assignment(&o.aggs, &aggs);
                let mut all_asts = o.keys.clone();
                all_asts.extend(o.aggs.iter().cloned());
                let mut all = keys.clone();
                all.extend(aggs.iter().cloned());
                self.check_duplicate_fields("aggregate", &all_asts, &all);
                let ops = self.aggregate_ops(o.loc, o.limit, keys, &o.aggs, aggs);
                let mut paths = key_paths;
                paths.extend(agg_paths);
                let typ = self.ck_paths_to_type(&paths);
                let mut seq = seq;
                seq.extend(ops);
                (seq, typ)
            }
            ast::Op::ForkOp(o) => {
                let (seq, types) = self.fork_op(o, seq, in_type);
                let typ = self.ck_fuse(&types);
                (seq, typ)
            }
            ast::Op::ScopeOp(o) => self.scope_op(o, seq, in_type),
            ast::Op::SwitchOp(o) => {
                let (seq, types) = self.switch_op(o, seq, in_type);
                let typ = self.ck_fuse(&types);
                (seq, typ)
            }
            ast::Op::CountOp(o) => self.count_op(o, seq, in_type),
            ast::Op::CutOp(o) => self.cut_op(o, seq, in_type),
            ast::Op::DebugOp(o) => {
                let (e, _) = self.expr_nullable(o.expr.as_ref(), in_type);
                let e = e.unwrap_or_else(|| {
                    let n = o.expr.as_ref().map(|x| x.loc()).unwrap_or(sem::NONE);
                    sem::new_this(n, Vec::new())
                });
                let mut f = None;
                if let Some(filter) = &o.filter {
                    let (fe, typ) = self.expr_nullable(Some(filter), in_type);
                    self.ck_boolean(filter.loc(), &typ);
                    f = fe;
                }
                (
                    push(
                        seq,
                        sem::Op::Debug(sem::DebugOp {
                            node: o.loc,
                            expr: e,
                            filter: f,
                        }),
                    ),
                    in_type.clone(),
                )
            }
            ast::Op::DistinctOp(o) => {
                let (e, _) = self.expr(&o.expr, in_type);
                (
                    push(
                        seq,
                        sem::Op::Distinct(sem::DistinctOp {
                            node: o.loc,
                            expr: e,
                            tuple: false,
                        }),
                    ),
                    in_type.clone(),
                )
            }
            ast::Op::DropOp(o) => {
                // Drop passes through values that aren't records, so the fields
                // aren't type checked against the input as expressions would be.
                // Instead, dropPaths checks that the fields are present.
                let unknown = self.unknown();
                let (args, _) = self.fields(&o.args, &unknown);
                if args.is_empty() {
                    self.error(o.loc, "no fields given");
                    return (push(seq, sem::Op::bad()), self.unknown());
                }
                // Go panics here when a field is bad (e.g., drop this),
                // after reporting the error.
                let typ = match self.ck_lvals_to_paths(&args) {
                    Some(drops) => self.ck_drop_paths(in_type, &drops),
                    None => self.unknown(),
                };
                (
                    push(seq, sem::Op::Drop(sem::DropOp { node: o.loc, args })),
                    typ,
                )
            }
            ast::Op::SortOp(o) => {
                let mut sort_exprs = Vec::new();
                for e in &o.exprs {
                    sort_exprs.push(self.sort_expr(None, e, o.reverse, in_type));
                }
                let reverse = o.reverse && sort_exprs.is_empty();
                (
                    push(
                        seq,
                        sem::Op::Sort(sem::SortOp {
                            node: o.loc,
                            exprs: sort_exprs,
                            reverse,
                        }),
                    ),
                    in_type.clone(),
                )
            }
            ast::Op::HeadOp(o) => {
                let count = match &o.count {
                    Some(c) => self.must_eval_positive_integer(c),
                    None => 1,
                };
                (
                    push(seq, sem::Op::Head(sem::HeadOp { node: o.loc, count })),
                    in_type.clone(),
                )
            }
            ast::Op::InferOp(o) => {
                let limit = match &o.limit {
                    Some(c) => self.must_eval_positive_integer(c),
                    None => 100,
                };
                (
                    push(seq, sem::Op::Infer(sem::InferOp { node: o.loc, limit })),
                    in_type.clone(),
                )
            }
            ast::Op::TailOp(o) => {
                let count = match &o.count {
                    Some(c) => self.must_eval_positive_integer(c),
                    None => 1,
                };
                (
                    push(seq, sem::Op::Tail(sem::TailOp { node: o.loc, count })),
                    in_type.clone(),
                )
            }
            ast::Op::SkipOp(o) => {
                let count = self.must_eval_positive_integer(&o.count);
                (
                    push(seq, sem::Op::Skip(sem::SkipOp { node: o.loc, count })),
                    in_type.clone(),
                )
            }
            ast::Op::UniqOp(o) => {
                // Don't bother type checking -c.
                let typ = if o.cflag {
                    self.unknown()
                } else {
                    in_type.clone()
                };
                (
                    push(
                        seq,
                        sem::Op::Uniq(sem::UniqOp {
                            node: o.loc,
                            cflag: o.cflag,
                        }),
                    ),
                    typ,
                )
            }
            ast::Op::PassOp(o) => (
                push(seq, sem::Op::Pass(sem::PassOp { node: o.loc })),
                in_type.clone(),
            ),
            ast::Op::ExprOp(o) => self.expr_op(&o.expr, seq, in_type),
            ast::Op::CallOp(o) => self.call_op(o, seq, in_type),
            ast::Op::SearchOp(o) => {
                let (e, typ) = self.expr(&o.expr, in_type);
                self.ck_boolean(o.expr.loc(), &typ);
                let out = self.ck_narrow(in_type, &e);
                (
                    push(
                        seq,
                        sem::Op::Filter(sem::FilterOp {
                            node: o.loc,
                            expr: e,
                        }),
                    ),
                    out,
                )
            }
            ast::Op::WhereOp(o) => {
                let (e, typ) = self.expr(&o.expr, in_type);
                self.ck_boolean(o.expr.loc(), &typ);
                let out = self.ck_narrow(in_type, &e);
                (
                    push(
                        seq,
                        sem::Op::Filter(sem::FilterOp {
                            node: o.loc,
                            expr: e,
                        }),
                    ),
                    out,
                )
            }
            ast::Op::TopOp(o) => {
                let mut limit = 1;
                if let Some(l) = &o.limit {
                    let (le, _) = self.expr(l, in_type);
                    let Some(val) = self.must_eval(&le) else {
                        return (push(seq, sem::Op::bad()), self.unknown());
                    };
                    let id = val.typ.id();
                    if !(superdb::Primitive::Int8.id()..=superdb::Primitive::Time.id())
                        .contains(&id)
                    {
                        self.error(l.loc(), "limit argument must be an integer");
                        return (push(seq, sem::Op::bad()), self.unknown());
                    }
                    limit = val.as_int();
                    if limit < 1 {
                        self.error(l.loc(), "limit argument value must be greater than 0");
                        return (push(seq, sem::Op::bad()), self.unknown());
                    }
                }
                let mut exprs = Vec::new();
                for e in &o.exprs {
                    exprs.push(self.sort_expr(None, e, o.reverse, in_type));
                }
                let reverse = o.reverse && exprs.is_empty();
                (
                    push(
                        seq,
                        sem::Op::Top(sem::TopOp {
                            node: o.loc,
                            limit,
                            exprs,
                            reverse,
                        }),
                    ),
                    in_type.clone(),
                )
            }
            ast::Op::PutOp(o) => {
                let (assignments, paths) = self.assignments(&o.args, in_type);
                self.check_results(&o.args, &paths);
                // We can do collision checking on static paths, so check what we can.
                let mut fields = Vec::new();
                for a in &assignments {
                    if let sem::Expr::This(this) = &a.lhs {
                        fields.push(sem::chain_path(&this.chain));
                    }
                }
                if let Err(err) = check_put_fields(&fields) {
                    self.error(o.loc, err);
                }
                let typ = self.ck_put_paths(in_type, &paths);
                (
                    push(
                        seq,
                        sem::Op::Put(sem::PutOp {
                            node: o.loc,
                            args: assignments,
                        }),
                    ),
                    typ,
                )
            }
            ast::Op::AssignmentOp(o) => {
                let (ops, typ) = self.assignment_op(o, in_type);
                let mut seq = seq;
                seq.extend(ops);
                (seq, typ)
            }
            ast::Op::RenameOp(o) => {
                let mut assignments = Vec::new();
                for fa in &o.args {
                    let (assign, _) = self.assignment(fa, in_type);
                    if super::expr::is_lval(&assign.rhs).is_none() {
                        self.error(fa.rhs.loc(), "illegal right-hand side of assignment");
                    }
                    // If both paths are static validate them. Otherwise this will be
                    // done at runtime.
                    if let (sem::Expr::This(lhs), sem::Expr::This(rhs)) = (&assign.lhs, &assign.rhs)
                        && let Err(err) = check_rename_field(
                            &sem::chain_path(&lhs.chain),
                            &sem::chain_path(&rhs.chain),
                        )
                    {
                        self.error(fa.loc, err);
                    }
                    assignments.push(assign);
                }
                // Type checking for rename TBD.  Return unknown here.
                (
                    push(
                        seq,
                        sem::Op::Rename(sem::RenameOp {
                            node: o.loc,
                            args: assignments,
                        }),
                    ),
                    self.unknown(),
                )
            }
            ast::Op::FuseOp(o) => (
                push(
                    seq,
                    sem::Op::Fuse(sem::FuseOp {
                        node: o.loc,
                        complete: o.complete,
                    }),
                ),
                in_type.clone(),
            ),
            ast::Op::JoinOp(o) => self.join_op(o, seq, std::slice::from_ref(in_type)),
            ast::Op::MergeOp(o) => {
                let ok = matches!(
                    sem::last_op(&seq),
                    Some(sem::Op::Fork(_) | sem::Op::Switch(_))
                );
                if !ok {
                    self.error(o.loc, "merge operator must follow fork or switch");
                }
                let mut exprs = Vec::new();
                for e in &o.exprs {
                    exprs.push(self.sort_expr(None, e, false, in_type));
                }
                (
                    push(seq, sem::Op::Merge(sem::MergeOp { node: o.loc, exprs })),
                    in_type.clone(),
                )
            }
            ast::Op::UnnestOp(o) => {
                let (e, typ, field) = self.unnest_expr(o, in_type);
                self.enter_scope();
                let mut typ = self.ck_unnest(o.expr.loc(), &typ, &field);
                // Go: o.Body is nil when there's no body (the parser makes
                // an empty body nil).
                let mut body = None;
                if !o.body.is_empty() {
                    let (b, t) = self.with_in_body(true, |t| t.seq(&o.body, typ));
                    body = Some(b);
                    typ = t;
                }
                self.exit_scope();
                (
                    push(
                        seq,
                        sem::Op::Unnest(sem::UnnestOp {
                            node: o.loc,
                            expr: e,
                            field,
                            body,
                        }),
                    ),
                    typ,
                )
            }
            ast::Op::ShapesOp(o) => {
                let n = o.loc;
                let e = match &o.expr {
                    Some(x) => self.expr(x, in_type).0,
                    None => sem::new_this(n, Vec::new()),
                };
                let mut seq = seq;
                seq.push(sem::Op::Filter(sem::FilterOp {
                    node: n,
                    expr: sem::new_unary(
                        n,
                        "!",
                        sem::Expr::IsNull(sem::IsNullExpr {
                            node: n,
                            expr: Box::new(e.clone()),
                        }),
                    ),
                }));
                seq.push(sem::Op::Aggregate(sem::AggregateOp {
                    node: n,
                    limit: 0,
                    aggs: vec![sem::Assignment {
                        node: n,
                        lhs: sem::new_this(n, sem::new_chain(&["sample"])),
                        rhs: sem::Expr::AggFunc(sem::AggFunc {
                            node: n,
                            name: "any".into(),
                            distinct: false,
                            expr: Some(Box::new(e.clone())),
                            params: Vec::new(),
                            filter: None,
                        }),
                    }],
                    keys: vec![sem::Assignment {
                        node: n,
                        lhs: sem::new_this(n, sem::new_chain(&["shape"])),
                        rhs: sem::new_call(n, "typeof", vec![e]),
                    }],
                }));
                seq.push(sem::new_values(
                    n,
                    vec![sem::new_this(n, sem::new_chain(&["sample"]))],
                ));
                (seq, self.unknown())
            }
            ast::Op::AssertOp(o) => {
                let (cond, _) = self.expr(&o.expr, in_type);
                // 'assert EXPR' is equivalent to
                // 'values EXPR ? this : error({message: "assertion failed", "expr": EXPR_text, "on": this}'
                let fields = vec![
                    Field::new("message", Type::STRING),
                    Field::new("expr", Type::STRING),
                    Field::new("on", in_type.clone()),
                ];
                let rec = self.sctx.must_lookup_type_record(fields);
                let err_type = self.sctx.lookup_type_error(&rec);
                let out_type = self.ck_fuse(&[in_type.clone(), err_type]);
                let en = o.expr.loc();
                let elems = vec![
                    sem::RecordElem::Field(sem::FieldElem {
                        node: en,
                        name: "message".into(),
                        value: self.literal_string(o.loc, "assertion failed"),
                    }),
                    sem::RecordElem::Field(sem::FieldElem {
                        node: en,
                        name: "expr".into(),
                        value: self.literal_string(o.loc, &o.text),
                    }),
                    sem::RecordElem::Field(sem::FieldElem {
                        node: en,
                        name: "on".into(),
                        value: sem::new_this(en, Vec::new()),
                    }),
                ];
                let cond = sem::Expr::Cond(sem::CondExpr {
                    node: en,
                    cond: Box::new(cond),
                    then: Box::new(sem::new_this(o.loc, Vec::new())),
                    else_: Some(Box::new(sem::new_call(
                        en,
                        "error",
                        vec![sem::Expr::Record(sem::RecordExpr { node: en, elems })],
                    ))),
                });
                (push(seq, sem::new_values(o.loc, vec![cond])), out_type)
            }
            ast::Op::ValuesOp(o) => {
                let (exprs, types) = self.exprs(&o.exprs, in_type);
                for (k, typ) in types.iter().enumerate() {
                    self.ck_result(o.exprs[k].loc(), typ);
                }
                let typ = self.ck_values(&types);
                (push(seq, sem::new_values(o.loc, exprs)), typ)
            }
            ast::Op::Script(o) => {
                self.error(o.loc, "a script of multiple statements cannot be used here");
                (push(seq, sem::Op::bad()), bad_type())
            }
            ast::Op::LoadOp(o) => {
                if !self.env.is_attached() {
                    self.error(
                        o.loc,
                        "load operator cannot be used without an attached database",
                    );
                    return (bad_seq(), bad_type());
                }
                let table = match Uuid::parse_id(&o.table.text) {
                    Some(id) => id,
                    None => match self.env.table_id(&o.table.text) {
                        Ok(id) => id,
                        Err(err) => {
                            self.error(o.loc, err);
                            return (push(seq, sem::Op::bad()), bad_type());
                        }
                    },
                };
                let op_args = self.op_args(&o.args, &["commit", "author", "message", "meta"]);
                let (branch, _) = self.text_arg(&op_args, "commit");
                let (author, _) = self.text_arg(&op_args, "author");
                let (message, _) = self.text_arg(&op_args, "message");
                let (meta, _) = self.text_arg(&op_args, "meta");
                self.written_tables.insert(table);
                let load = sem::Op::Load(sem::LoadOp {
                    node: o.loc,
                    table,
                    branch,
                    author,
                    message,
                    meta,
                });
                (push(seq, load), self.unknown())
            }
            ast::Op::OutputOp(o) => (
                push(
                    seq,
                    sem::Op::Output(sem::OutputOp {
                        node: o.loc,
                        name: o.name.name.clone(),
                    }),
                ),
                self.unknown(),
            ),
        }
    }

    fn count_op(&mut self, o: &ast::CountOp, seq: Seq, in_type: &Type) -> (Seq, Type) {
        let alias;
        let mut expr = None;
        let mut fields = Vec::new();
        match &o.expr {
            None => {
                alias = "count".to_string();
                expr = Some(sem::Expr::Record(sem::RecordExpr {
                    node: sem::NONE,
                    elems: vec![sem::RecordElem::Field(sem::FieldElem {
                        node: sem::NONE,
                        name: "that".into(),
                        value: sem::new_this(sem::NONE, Vec::new()),
                    })],
                }));
                fields.push(Field::new("that", in_type.clone()));
            }
            Some(rec) => {
                let n = rec.elems.len();
                if n == 0 {
                    self.error(rec.loc, "count record expression must not be empty");
                    return (push(seq, sem::Op::bad()), self.unknown());
                }
                let last = &rec.elems[n - 1];
                let mut a = String::new();
                if let ast::RecordElem::ExprElem(ee) = last
                    && let ast::Expr::IDExpr(id) = &ee.expr
                {
                    a = id.id.name.clone();
                }
                if a.is_empty() {
                    self.error(
                        last.loc(),
                        "last element in record expression for count must be an identifier",
                    );
                    return (push(seq, sem::Op::bad()), self.unknown());
                }
                alias = a;
                if n > 1 {
                    let ae = ast::Expr::from(ast::RecordExpr {
                        elems: rec.elems[..n - 1].to_vec(),
                        loc: rec.loc,
                    });
                    let (e, typ) = self.expr(&ae, in_type);
                    let sem::Expr::Record(_) = &e else {
                        return (push(seq, sem::Op::bad()), self.unknown());
                    };
                    expr = Some(e);
                    // Check that typ is a legit TypeRecord and not unknown.
                    let Type::Record(_) = &typ else {
                        // We don't know the type of the non-count fields so
                        // just propagate unknown.
                        return (
                            push(
                                seq,
                                sem::Op::Count(sem::CountOp {
                                    node: o.loc,
                                    alias,
                                    expr,
                                }),
                            ),
                            self.unknown(),
                        );
                    };
                    fields = typ.fields().unwrap_or(&[]).to_vec();
                }
            }
        }
        // The count replaces a field of the same name, as at run time.
        match fields.iter_mut().find(|f| f.name == alias) {
            Some(f) => f.ty = Type::INT64,
            None => fields.push(Field::new(alias.clone(), Type::INT64)),
        }
        let typ = self.sctx.must_lookup_type_record(fields);
        (
            push(
                seq,
                sem::Op::Count(sem::CountOp {
                    node: o.loc,
                    alias,
                    expr,
                }),
            ),
            typ,
        )
    }

    fn cut_op(&mut self, o: &ast::CutOp, seq: Seq, in_type: &Type) -> (Seq, Type) {
        // When cutting an lval with no LHS, promote the lval to the LHS so
        // it is not auto-inferred.  (Go changes the AST in place.)
        let mut args = o.args.clone();
        for arg in args.iter_mut() {
            if arg.lhs.is_none() {
                // Push and pop to prevent duplicating errors from assignments below.
                self.push_errs();
                let (rhs, _) = self.expr(&arg.rhs, in_type);
                self.pop_errs();
                if super::expr::is_lval(&rhs).is_some() {
                    arg.lhs = Some(arg.rhs.clone());
                }
            }
        }
        let (assignments, paths) = self.assignments(&args, in_type);
        // Collect static paths so we can check on what is available.
        let mut fields = Vec::new();
        let mut bad = false;
        for a in &assignments {
            match &a.lhs {
                sem::Expr::This(lhs) => fields.push(sem::chain_path(&lhs.chain)),
                sem::Expr::Bad(_) => bad = true,
                _ => {
                    self.error(a.node, "cut requires static field names");
                    bad = true;
                }
            }
        }
        if bad {
            return (push(seq, sem::Op::bad()), self.unknown());
        }
        if let Err(err) = check_record_builder(&fields) {
            self.error(assignments_loc(&args), err);
            return (push(seq, sem::Op::bad()), self.unknown());
        }
        self.check_results(&args, &paths);
        let typ = self.ck_paths_to_type(&paths);
        (
            push(
                seq,
                sem::Op::Cut(sem::CutOp {
                    node: o.loc,
                    args: assignments,
                }),
            ),
            typ,
        )
    }

    pub fn fork_op(&mut self, op: &ast::ForkOp, seq: Seq, in_type: &Type) -> (Seq, Vec<Type>) {
        let mut paths = Vec::new();
        let mut types = Vec::new();
        for p in &op.paths {
            let (s, typ) = self.body_seq(&seq, p, in_type.clone());
            paths.push(s);
            types.push(typ);
        }
        (
            push(
                seq,
                sem::Op::Fork(sem::ForkOp {
                    node: sem::NONE,
                    paths,
                }),
            ),
            types,
        )
    }

    pub fn join_op(&mut self, op: &ast::JoinOp, parent: Seq, in_types: &[Type]) -> (Seq, Type) {
        let mut subquery = None;
        let right_type;
        let left_type = in_types[0].clone();
        // Go: op.RightInput is nil when there's no subquery.
        if !op.right_input.is_empty() {
            // With a subquery, we need exactly one parent.
            if in_types.len() != 1 {
                self.error(op.loc, "join with subquery requires a single pipe parent");
                return (push(parent, sem::Op::bad()), bad_type());
            }
            let (mut s, t) = self.with_in_body(false, |t| t.seq(&op.right_input, Type::NULL));
            if self.in_body && super::reads_input(&s) {
                // The fork below gives the subquery the body's input, but
                // the subquery runs once, not once per value of it.
                s.insert(0, sem::Op::NullScan(sem::NullScan { node: sem::NONE }));
            }
            subquery = Some(s);
            right_type = t;
        } else {
            // When there's no subquery, we need two parents.
            if in_types.len() != 2 {
                self.error(op.loc, "join without subquery requires two pipe parents");
                return (push(parent, sem::Op::bad()), bad_type());
            }
            right_type = in_types[1].clone();
        }
        let (mut left_alias, mut right_alias) = ("left".to_string(), "right".to_string());
        if let Some(alias) = &op.alias {
            left_alias = alias.left.name.clone();
            right_alias = alias.right.name.clone();
        }
        if left_alias == right_alias {
            let loc = op.alias.as_ref().map(|a| a.loc).unwrap_or(sem::NONE);
            self.error(loc, "left and right join aliases cannot be the same");
            return (push(parent, sem::Op::bad()), self.unknown());
        }
        let typ = self.sctx.must_lookup_type_record(vec![
            Field::new(left_alias.clone(), left_type.clone()),
            Field::new(right_alias.clone(), right_type.clone()),
        ]);
        let cond = op
            .cond
            .as_ref()
            .map(|c| self.pipe_join_cond(c, &left_alias, &right_alias, &typ));
        let style = if op.style.is_empty() {
            "inner".to_string()
        } else {
            op.style.clone()
        };
        let out_type =
            self.ck_join_type(&style, &left_alias, &right_alias, &left_type, &right_type);
        let join = sem::Op::Join(sem::JoinOp {
            node: op.loc,
            style,
            left_alias,
            right_alias,
            cond,
        });
        let Some(subquery) = subquery else {
            return (push(parent, join), out_type);
        };
        let mut parent = parent;
        if parent.is_empty() {
            parent.push(sem::Op::Pass(sem::PassOp { node: op.loc }));
        }
        let fork = sem::Op::Fork(sem::ForkOp {
            node: sem::NONE,
            paths: vec![parent, subquery],
        });
        (vec![fork, join], out_type)
    }

    fn pipe_join_cond(
        &mut self,
        cond: &ast::JoinCond,
        left_alias: &str,
        right_alias: &str,
        in_type: &Type,
    ) -> sem::Expr {
        match cond {
            ast::JoinCond::JoinOnCond(cond) => {
                let (e, typ) = self.expr(&cond.expr, in_type);
                self.ck_boolean(cond.expr.loc(), &typ);
                let mut bad = 0;
                super::projection::walk_this(&e, &mut |this| {
                    if this.chain.is_empty() {
                        bad += 1;
                    }
                });
                for _ in 0..bad {
                    self.error(cond.expr.loc(), "join expression cannot refer to \"this\"");
                }
                e
            }
            ast::JoinCond::JoinUsingCond(cond) => {
                let mut exprs = Vec::new();
                for id in &cond.fields {
                    let lhs = sem::new_this(id.loc, sem::new_chain(&[left_alias, &id.name]));
                    let rhs = sem::new_this(id.loc, sem::new_chain(&[right_alias, &id.name]));
                    exprs.push(sem::new_binary(id.loc, "==", lhs, rhs));
                }
                and_using_exprs(cond.loc, exprs)
            }
        }
    }

    pub fn switch_op(&mut self, op: &ast::SwitchOp, seq: Seq, in_type: &Type) -> (Seq, Vec<Type>) {
        let mut types = Vec::new();
        let expr = op.expr.as_ref().map(|e| self.expr(e, in_type).0);
        let mut cases = Vec::new();
        for c in &op.cases {
            let mut e = None;
            if let Some(ce) = &c.expr {
                let (ce_sem, typ) = self.expr(ce, in_type);
                if op.expr.is_none() {
                    // Each case is a condition.
                    self.ck_boolean(ce.loc(), &typ);
                }
                e = Some(ce_sem);
            } else if op.expr.is_none() {
                e = Some(sem::new_literal(
                    op.loc,
                    &Value::Bool(true),
                    &Type::BOOL,
                    Some(&self.defs),
                ));
            }
            let narrowed = self.ck_narrow_case(in_type, expr.as_ref(), e.as_ref());
            let (path, typ) = self.body_seq(&seq, &c.path, narrowed);
            types.push(typ);
            cases.push(sem::Case { expr: e, path });
        }
        (
            push(
                seq,
                sem::Op::Switch(sem::SwitchOp {
                    node: op.loc,
                    expr,
                    cases,
                }),
            ),
            types,
        )
    }

    fn singleton_agg(
        &mut self,
        assignment: &ast::Assignment,
        seq: Seq,
        in_type: &Type,
    ) -> Option<(Seq, Type)> {
        if assignment.lhs.is_some() {
            return None;
        }
        let (out, path) = self.assignment(assignment, in_type);
        let this = match &out.lhs {
            sem::Expr::This(this) if this.chain.len() == 1 => this.clone(),
            _ => return None,
        };
        // The return type is simply pulled out of the path since the
        // single column of the record is emitted, e.g., a singleton
        // count() yields an int64 not a {count:int64}.
        let mut seq = seq;
        seq.extend(self.aggregate_ops(
            assignment.loc,
            0,
            Vec::new(),
            std::slice::from_ref(assignment),
            vec![out],
        ));
        seq.push(sem::new_values(assignment.loc, vec![sem::Expr::This(this)]));
        Some((seq, path.typ))
    }

    fn singleton_key(
        &mut self,
        agg: &ast::Assignment,
        seq: Seq,
        in_type: &Type,
    ) -> Option<(Seq, Type)> {
        if agg.lhs.is_some() {
            return None;
        }
        let (out, path) = self.assignment(agg, in_type);
        let this = match &out.lhs {
            sem::Expr::This(this) if this.chain.len() == 1 => this.clone(),
            _ => return None,
        };
        // A plain none key disappears from the aggregate's record (see the
        // aggregate operator), so the key's value is none when the record
        // doesn't have its field, and values drops it.
        let n = out.node;
        let name = sem::Expr::Primitive(sem::PrimitiveExpr {
            node: n,
            value: superdb::sup::quoted_string(&this.chain[0].id),
        });
        let key = sem::Expr::Cond(sem::CondExpr {
            node: n,
            cond: Box::new(sem::new_call(
                n,
                "has",
                vec![sem::new_this(n, Vec::new()), name],
            )),
            then: Box::new(sem::Expr::This(this)),
            else_: Some(Box::new(sem::Expr::Primitive(sem::PrimitiveExpr {
                node: n,
                value: "none".into(),
            }))),
        });
        let mut seq = seq;
        seq.push(sem::Op::Aggregate(sem::AggregateOp {
            node: n,
            limit: 0,
            keys: vec![out],
            aggs: Vec::new(),
        }));
        seq.push(sem::new_values(n, vec![key]));
        let unwrapped = self.ck_unwrap_options(&path.typ);
        Some((seq, self.ck_values(&[unwrapped])))
    }

    /// semDecls enters a block of declarations into the current scope.
    pub fn decls(&mut self, decls: &[ast::Decl]) {
        let mut type_decls = Vec::new();
        let mut type_query_decls = Vec::new();
        for d in decls {
            match d {
                ast::Decl::ConstDecl(d) => self.const_decl(d),
                ast::Decl::FuncDecl(d) => self.func_decl(d),
                ast::Decl::OpDecl(d) => self.op_decl(d),
                ast::Decl::PragmaDecl(d) => self.pragma_decl(d),
                ast::Decl::QueryDecl(d) => self.query_decl(d),
                ast::Decl::TypeDecl(d) => type_decls.push(d.clone()),
                ast::Decl::TypeQueryDecl(d) => type_query_decls.push(d.clone()),
            }
        }
        if !type_decls.is_empty() {
            self.type_decls(&type_decls);
        }
        // Type queries are run after the other type declarations are bound so
        // the queries may refer to them.
        for d in &type_query_decls {
            self.type_query_decl(d);
        }
    }

    pub fn resolve_const_decl(&mut self, c: &Rc<RefCell<ConstDecl>>) -> sem::Expr {
        if let Some(e) = &c.borrow().expr {
            return e.clone();
        }
        let pending = c.borrow().pending;
        if !pending {
            c.borrow_mut().pending = true;
            let cscope = c.borrow().scope.clone();
            let save = std::mem::replace(&mut self.scope, Scope::new(Some(cscope)));
            let decl = c.borrow().decl.clone();
            let (e, _) = self.expr(&decl.expr, &Type::NULL);
            let e = self.must_eval_const(&e);
            let mut cb = c.borrow_mut();
            cb.pending = false;
            // A cyclic reference may have set the expression already.
            if cb.expr.is_none() {
                cb.expr = Some(e);
            }
            drop(cb);
            self.scope = save;
        } else {
            let decl = c.borrow().decl.clone();
            self.error(
                decl.name.loc,
                format!(
                    "const {} involved in cyclic dependency",
                    quote(&decl.name.name)
                ),
            );
            c.borrow_mut().expr = Some(sem::Expr::bad());
        }
        c.borrow().expr.clone().expect("const expr")
    }

    fn const_decl(&mut self, c: &Arc<ast::ConstDecl>) {
        let decl = Rc::new(RefCell::new(ConstDecl {
            decl: c.clone(),
            expr: None,
            scope: self.scope.clone(),
            pending: false,
        }));
        if let Err(err) = self.bind_symbol(&c.name.name, Entry::ConstDecl(decl)) {
            self.error(c.name.loc, err);
        }
    }

    pub fn resolve_query_decl(&mut self, q: &Rc<RefCell<QueryDecl>>) -> Option<(Seq, Type)> {
        {
            let qb = q.borrow();
            if let Some(body) = &qb.body {
                return Some((body.clone(), qb.typ.clone().unwrap_or(Type::NULL)));
            }
        }
        let pending = q.borrow().pending;
        if !pending {
            q.borrow_mut().pending = true;
            let qscope = q.borrow().scope.clone();
            let save = std::mem::replace(&mut self.scope, Scope::new(Some(qscope)));
            let decl = q.borrow().decl.clone();
            let (mut body, typ) = self.with_in_body(false, |t| t.seq(&decl.body, Type::NULL));
            if decl.materialized {
                body =
                    self.new_materialized_scan(decl.loc, &decl.name.name, body, Some(typ.clone()));
            }
            let mut qb = q.borrow_mut();
            qb.pending = false;
            qb.body = Some(body);
            qb.typ = Some(typ);
            drop(qb);
            self.scope = save;
        } else {
            let decl = q.borrow().decl.clone();
            self.error(
                decl.name.loc,
                format!(
                    "named query {} involved in cyclic dependency",
                    quote(&decl.name.name)
                ),
            );
            q.borrow_mut().body = Some(bad_seq());
        }
        let qb = q.borrow();
        // Go returns nil for an empty body (so the name doesn't resolve).
        match &qb.body {
            Some(b) if !b.is_empty() => Some((b.clone(), qb.typ.clone().unwrap_or(Type::NULL))),
            _ => None,
        }
    }

    fn query_decl(&mut self, q: &Arc<ast::QueryDecl>) {
        let decl = Rc::new(RefCell::new(QueryDecl {
            decl: q.clone(),
            body: None,
            typ: None,
            scope: self.scope.clone(),
            pending: false,
        }));
        if let Err(err) = self.bind_symbol(&q.name.name, Entry::QueryDecl(decl)) {
            self.error(q.name.loc, err);
        }
    }

    fn type_decls(&mut self, input: &[Arc<ast::TypeDecl>]) {
        // First check for name collisions within the scope since
        // BindTypeScope requires unique names to avoid deadlocks.
        let mut names = HashSet::new();
        let mut decls = Vec::new();
        for d in input {
            let name = &d.name.name;
            if names.contains(name) {
                self.error(d.name.loc, format!("type {} already exists", quote(name)));
                continue;
            }
            names.insert(name.clone());
            decls.push(d.clone());
        }
        let decl_refs: Vec<ast::TypeDecl> = decls.iter().map(|d| (**d).clone()).collect();
        let (ids, errs) = self.bind_type_scope(&decl_refs);
        if let Some(errs) = errs {
            self.failed_type_names
                .extend(decls.iter().map(|d| d.name.name.clone()));
            for (k, err) in errs.into_iter().enumerate() {
                if let Some(err) = err {
                    self.error(decls[k].typ.loc(), err);
                }
            }
            return;
        }
        for (k, d) in decls.iter().enumerate() {
            let type_ref = sem::Expr::Type(sem::TypeExpr {
                node: d.typ.loc(),
                id: ids[k],
            });
            if let Err(err) = self.bind_symbol(&d.name.name, Entry::Expr(type_ref)) {
                self.error(d.name.loc, err);
            }
        }
    }

    /// typeQueryDecl runs the query of d, which must yield a single type value,
    /// and binds d's name to that type.
    fn type_query_decl(&mut self, d: &Arc<ast::TypeQueryDecl>) {
        let sq = ast::Expr::SubqueryExpr(Arc::new(ast::SubqueryExpr {
            materialized: false,
            body: d.body.clone(),
            array: false,
            loc: d.loc,
        }));
        let (e, _) = self.expr(&sq, &Type::NULL);
        let Some(val) = self.must_eval_with(&e, true) else {
            return;
        };
        let name = &d.name.name;
        // Go's Value.Under: without named, ref, union and super wrappers.
        let mut v = &val.val;
        while let Value::Named(_, inner)
        | Value::Ref(_, inner)
        | Value::Union(_, inner)
        | Value::Super(_, inner, _) = v
        {
            v = inner;
        }
        if let Value::Error(_) = v {
            self.error(
                d.loc,
                format!(
                    "type query for {}: {}",
                    quote(name),
                    superdb::sup::format_value_fused(v)
                ),
            );
            return;
        }
        if let Value::None = v {
            self.error(
                d.loc,
                format!(
                    "type query for {} must yield a single type value but yielded no values",
                    quote(name)
                ),
            );
            return;
        }
        let Value::Type(typ) = v else {
            self.error(
                d.loc,
                format!(
                    "type query for {} must yield a single type value: {}",
                    quote(name),
                    superdb::sup::format_value_fused(v)
                ),
            );
            return;
        };
        // Bind the name in the query's type context (defs) as type
        // declarations do.
        let local = match self.defs.translate_type(typ) {
            Ok(t) => t,
            Err(err) => {
                self.error(d.loc, err.to_string());
                return;
            }
        };
        let named = match self.defs.lookup_type_named(name, &local) {
            Ok(t) => t,
            Err(err) => {
                self.error(d.name.loc, err.to_string());
                return;
            }
        };
        let type_ref = sem::Expr::Type(sem::TypeExpr {
            node: d.loc,
            id: named.type_id(),
        });
        if let Err(err) = self.bind_symbol(name, Entry::Expr(type_ref)) {
            self.error(d.name.loc, err);
        }
    }

    fn func_decl(&mut self, d: &Arc<ast::FuncDecl>) {
        self.check_lambda_params(&d.lambda);
        let id = self.resolver.new_func_decl(
            &d.name.name,
            Arc::new(d.lambda.clone()),
            self.scope.clone(),
        );
        if let Err(err) = self.bind_symbol(&d.name.name, Entry::FuncDecl(id)) {
            self.error(d.name.loc, err);
        }
    }

    /// Reports each duplicate parameter of a function or lambda, as
    /// op_decl does for an operator's.  (Go doesn't check, and panics
    /// when the function is called.)
    pub fn check_lambda_params(&mut self, lambda: &ast::LambdaExpr) {
        let mut m = HashSet::new();
        for formal in &lambda.params {
            if !m.insert(&formal.name) {
                self.error(
                    formal.loc,
                    format!("duplicate parameter {}", quote(&formal.name)),
                );
            }
        }
    }

    fn op_decl(&mut self, d: &Arc<ast::OpDecl>) {
        let mut m = HashSet::new();
        for formal in &d.params {
            if m.contains(&formal.name) {
                self.error(
                    formal.loc,
                    format!("duplicate parameter {}", quote(&formal.name)),
                );
                let _ = self.bind_symbol(
                    &formal.name,
                    Entry::OpDecl(Rc::new(RefCell::new(OpDecl {
                        ast: None,
                        scope: None,
                        bad: true,
                    }))),
                );
                return;
            }
            m.insert(formal.name.clone());
        }
        let decl = OpDecl {
            ast: Some(d.clone()),
            scope: Some(self.scope.clone()),
            bad: false,
        };
        if let Err(err) = self.bind_symbol(&d.name.name, Entry::OpDecl(Rc::new(RefCell::new(decl))))
        {
            self.error(d.loc, err);
        }
    }

    fn pragma_decl(&mut self, d: &Arc<ast::PragmaDecl>) {
        let name = d.name.name.clone();
        if self.scope.borrow().pragmas.contains_key(&name) {
            self.error(d.name.loc, format!("{} redefined", quote(&name)));
            return;
        }
        let expr = d.expr.clone().unwrap_or_else(|| {
            ast::Expr::from(ast::Primitive {
                typ: "bool".into(),
                text: "true".into(),
                loc: d.name.loc,
            })
        });
        match name.as_str() {
            "index_base" => {
                let v = self.must_eval_positive_integer(&expr);
                if v <= 1 {
                    self.scope.borrow_mut().pragmas.insert(name, Pragma::Int(v));
                } else {
                    self.error(d.name.loc, "index_base must be 0 or 1");
                }
            }
            "pg" => {
                if let Some(v) = self.must_eval_bool(&expr) {
                    self.scope
                        .borrow_mut()
                        .pragmas
                        .insert(name, Pragma::Bool(v));
                }
            }
            _ => self.error(d.name.loc, format!("unknown pragma {}", quote(&name))),
        }
    }

    fn assignment_op(&mut self, p: &ast::AssignmentOp, in_type: &Type) -> (Seq, Type) {
        let mut aggs = Vec::new();
        let mut puts = Vec::new();
        let mut paths = Vec::new();
        for ast_assign in &p.assignments {
            // Partition assignments into aggs, including expressions over
            // aggregate functions like sum(x)*2, vs. puts.
            let (assign, path) = self.assignment(ast_assign, in_type);
            if contains_agg(&assign.rhs) {
                if !matches!(assign.lhs, sem::Expr::This(_)) {
                    let loc = ast_assign
                        .lhs
                        .as_ref()
                        .map(|l| l.loc())
                        .unwrap_or(sem::NONE);
                    self.error(loc, "aggregate output field must be static");
                }
                aggs.push(assign);
            } else {
                puts.push(assign);
                self.ck_result(ast_assign.rhs.loc(), &path.typ);
            }
            paths.push(path);
        }
        if !puts.is_empty() && !aggs.is_empty() {
            self.error(
                p.loc,
                "mix of aggregations and non-aggregations in assignment list",
            );
            return (bad_seq(), bad_type());
        }
        if !puts.is_empty() {
            let typ = self.ck_put_paths(in_type, &paths);
            return (
                vec![sem::Op::Put(sem::PutOp {
                    node: p.loc,
                    args: puts,
                })],
                typ,
            );
        }
        self.check_duplicate_fields("aggregate", &p.assignments, &aggs);
        let ops = self.aggregate_ops(p.loc, 0, Vec::new(), &p.assignments, aggs);
        (ops, self.ck_paths_to_type(&paths))
    }

    /// aggregateOps returns the ops for an aggregation with keys and with the
    /// outputs aggs, whose ASTs are aggAsts.
    pub fn aggregate_ops(
        &mut self,
        n: Node,
        limit: i64,
        keys: Vec<sem::Assignment>,
        agg_asts: &[ast::Assignment],
        aggs: Vec<sem::Assignment>,
    ) -> Seq {
        let plain = !aggs
            .iter()
            .any(|a| !matches!(a.rhs, sem::Expr::AggFunc(_) | sem::Expr::Bad(_)));
        if plain {
            return vec![sem::Op::Aggregate(sem::AggregateOp {
                node: n,
                limit,
                keys,
                aggs,
            })];
        }
        // Temporary names must not collide with the output fields.
        let mut used = HashSet::new();
        for a in keys.iter().chain(aggs.iter()) {
            if let sem::Expr::This(this) = &a.lhs
                && !this.chain.is_empty()
            {
                used.insert(this.chain[0].id.clone());
            }
        }
        let mut tmps: Vec<sem::Assignment> = Vec::new();
        let mut puts = Vec::new();
        for (k, a) in aggs.iter().enumerate() {
            if let sem::Expr::Bad(_) = a.rhs {
                continue;
            }
            if !contains_agg(&a.rhs) {
                self.error(
                    agg_asts[k].rhs.loc(),
                    "aggregate: output must call an aggregate function",
                );
                continue;
            }
            let rhs = super::projection::expr_walk(a.rhs.clone(), &mut |e| {
                if let sem::Expr::AggFunc(agg) = &e {
                    let agg = agg.clone();
                    for tmp in &tmps {
                        if super::compare::eq_expr(&sem::Expr::AggFunc(agg.clone()), &tmp.rhs) {
                            let sem::Expr::This(t) = &tmp.lhs else {
                                unreachable!()
                            };
                            return (sem::new_this(agg.node, t.chain.clone()), true);
                        }
                    }
                    let mut name = agg_tmp(tmps.len());
                    let mut k = tmps.len() + 1;
                    while used.contains(&name) {
                        name = format!("t{}_{}", tmps.len(), k);
                        k += 1;
                    }
                    used.insert(name.clone());
                    let node = agg.node;
                    tmps.push(sem::Assignment {
                        node,
                        lhs: sem::new_this(node, sem::new_chain(&[&name])),
                        rhs: sem::Expr::AggFunc(agg),
                    });
                    return (sem::new_this(node, sem::new_chain(&[&name])), true);
                }
                (e, false)
            });
            puts.push(sem::Assignment {
                node: a.node,
                lhs: a.lhs.clone(),
                rhs,
            });
        }
        let tmp_names: Vec<String> = tmps
            .iter()
            .map(|t| match &t.lhs {
                sem::Expr::This(this) => this.chain[0].id.clone(),
                _ => unreachable!(),
            })
            .collect();
        for put in &puts {
            self.check_agg_output_refs(&put.rhs, &keys, &tmp_names);
        }
        let drops = tmps.iter().map(|t| t.lhs.clone()).collect();
        vec![
            sem::Op::Aggregate(sem::AggregateOp {
                node: n,
                limit,
                keys,
                aggs: tmps,
            }),
            sem::Op::Put(sem::PutOp {
                node: n,
                args: puts,
            }),
            sem::Op::Drop(sem::DropOp {
                node: n,
                args: drops,
            }),
        ]
    }

    /// checkAggOutputRefs reports an error for each field reference in e that
    /// isn't to a temporary or a key.
    fn check_agg_output_refs(&mut self, e: &sem::Expr, keys: &[sem::Assignment], tmps: &[String]) {
        let mut errs = Vec::new();
        super::projection::expr_walk(e.clone(), &mut |e| {
            let sem::Expr::This(this) = &e else {
                return (e, false);
            };
            if !this.chain.is_empty() && tmps.contains(&this.chain[0].id) {
                return (e, true);
            }
            for key in keys {
                if let sem::Expr::This(k) = &key.lhs
                    && has_chain_prefix(&this.chain, &k.chain)
                {
                    return (e, true);
                }
            }
            let name = if this.chain.is_empty() {
                "this".to_string()
            } else {
                sem::path_string(&sem::chain_path(&this.chain))
            };
            errs.push((this.node, name));
            (e, true)
        });
        for (n, name) in errs {
            self.error(
                n,
                format!("aggregate: {name} must be a grouping key or inside an aggregate function"),
            );
        }
    }

    /// checkResults checks that the assigned values of a put or cut aren't missing.
    fn check_results(&mut self, asts: &[ast::Assignment], paths: &[PathType]) {
        for (k, path) in paths.iter().enumerate() {
            self.ck_result(asts[k].rhs.loc(), &path.typ);
        }
    }

    pub fn check_static_assignment(
        &mut self,
        asts: &[ast::Assignment],
        assignments: &[sem::Assignment],
    ) -> bool {
        for (k, assign) in assignments.iter().enumerate() {
            if let sem::Expr::Bad(_) = assign.lhs {
                continue;
            }
            if !matches!(assign.lhs, sem::Expr::This(_)) {
                let loc = asts[k].lhs.as_ref().map(|l| l.loc()).unwrap_or(sem::NONE);
                self.error(loc, "output field must be static");
                return true;
            }
        }
        false
    }

    /// checkDuplicateFields reports an error for each of assignments that
    /// assigns the same static field as an earlier one.
    pub fn check_duplicate_fields(
        &mut self,
        op: &str,
        asts: &[ast::Assignment],
        assignments: &[sem::Assignment],
    ) {
        let mut seen = HashSet::new();
        for (k, assign) in assignments.iter().enumerate() {
            let sem::Expr::This(this) = &assign.lhs else {
                continue;
            };
            let name = sem::path_string(&sem::chain_path(&this.chain));
            if seen.contains(&name) {
                let loc = match &asts[k].lhs {
                    Some(l) => l.loc(),
                    None => asts[k].rhs.loc(),
                };
                self.error(loc, format!("{op}: duplicate field: {}", quote(&name)));
                continue;
            }
            seen.insert(name);
        }
    }

    fn expr_op(&mut self, e: &ast::Expr, seq: Seq, in_type: &Type) -> (Seq, Type) {
        if let ast::Expr::CallExpr(call) = e {
            if let Some(out) = self.maybe_call_shortcut(call, seq.clone(), in_type) {
                return out;
            }
        } else if let ast::Expr::AggFuncExpr(agg) = e {
            return self.agg_func_shortcut(agg, seq, in_type);
        }
        // For stand-alone identifiers with no arguments, see if it's a user op
        // or a named query.
        if let ast::Expr::IDExpr(id) = e {
            if let Ok(decl) = self.lookup_op(&id.id.name) {
                let (op, typ) = match decl {
                    Some(decl) => {
                        let in_body = self.has_input(&seq);
                        self.with_in_body(in_body, |t| t.user_op(id.id.loc, &decl, &[], in_type))
                    }
                    // Go dereferences a nil decl here and panics; report it as
                    // a missing operator instead (see DIVERGENCES.md).
                    None => {
                        if let Some((query_seq, typ)) = self.lookup_query(&id.id.name) {
                            let mut seq = seq;
                            seq.extend(query_seq);
                            return (seq, typ);
                        }
                        return self.expr_op_value(e, seq, in_type);
                    }
                };
                let mut seq = seq;
                seq.extend(op);
                return (seq, typ);
            }
            if let Some((query_seq, typ)) = self.lookup_query(&id.id.name) {
                let mut seq = seq;
                seq.extend(query_seq);
                return (seq, typ);
            }
        }
        self.expr_op_value(e, seq, in_type)
    }

    fn expr_op_value(&mut self, e: &ast::Expr, seq: Seq, in_type: &Type) -> (Seq, Type) {
        let (out, typ) = self.expr(e, in_type);
        let Some(is_bool) = self.is_bool(&out) else {
            self.error(
                e.loc(),
                "expression with a recursive function call requires an explicit operator (e.g., values or where)",
            );
            return (push(seq, sem::Op::bad()), self.unknown());
        };
        if is_bool {
            let narrowed = self.ck_narrow(in_type, &out);
            return (
                push(
                    seq,
                    sem::Op::Filter(sem::FilterOp {
                        node: e.loc(),
                        expr: out,
                    }),
                ),
                narrowed,
            );
        }
        // As with the values operator, the value must not be missing and a
        // plain none is dropped.
        self.ck_result(e.loc(), &typ);
        let vt = self.ck_values(&[typ]);
        (push(seq, sem::new_values(e.loc(), vec![out])), vt)
    }

    /// isBool returns whether e has a Boolean result or None if that depends
    /// on the result of a recursive function call.
    fn is_bool(&self, e: &sem::Expr) -> Option<bool> {
        self.is_bool_expr(e, &mut HashSet::new())
    }

    fn is_bool_expr(&self, e: &sem::Expr, checking: &mut HashSet<String>) -> Option<bool> {
        match e {
            sem::Expr::Primitive(e) => Some(e.value == "true" || e.value == "false"),
            sem::Expr::Unary(e) => self.is_bool_expr(&e.operand, checking),
            sem::Expr::Binary(e) => Some(matches!(
                e.op.as_str(),
                "and" | "or" | "in" | "==" | "!=" | "<" | "<=" | ">" | ">="
            )),
            sem::Expr::Cond(e) => {
                let then_bool = self.is_bool_expr(&e.then, checking)?;
                // Go's CondExpr.Else is never nil here.
                let else_bool = match &e.else_ {
                    Some(x) => self.is_bool_expr(x, checking)?,
                    None => false,
                };
                Some(then_bool && else_bool)
            }
            sem::Expr::Call(e) => {
                if let Some(def) = self.resolver.funcs.get(&e.tag) {
                    if checking.contains(&e.tag) {
                        // A recursive call, whose result can't be known
                        // without the result of this function.
                        return None;
                    }
                    checking.insert(e.tag.clone());
                    let out = match &def.body {
                        Some(b) => self.is_bool_expr(b, checking),
                        None => Some(false),
                    };
                    checking.remove(&e.tag);
                    return out;
                }
                if e.tag == "cast" {
                    if e.args.len() != 2 {
                        return Some(false);
                    }
                    if let sem::Expr::Primitive(typval) = &e.args[1] {
                        return Some(typval.value == "bool");
                    }
                    return Some(false);
                }
                Some(super::functions::has_bool_result(&e.tag))
            }
            sem::Expr::IsNull(_) => Some(true),
            sem::Expr::SearchTerm(_) | sem::Expr::RegexpMatch(_) | sem::Expr::RegexpSearch(_) => {
                Some(true)
            }
            _ => Some(false),
        }
    }

    fn maybe_call_shortcut(
        &mut self,
        call: &ast::CallExpr,
        seq: Seq,
        in_type: &Type,
    ) -> Option<(Seq, Type)> {
        let ast::Expr::FuncNameExpr(f) = &call.func else {
            return None;
        };
        let name = f.name.clone();
        if let Some((agg, typ)) = self.maybe_convert_agg(call, in_type) {
            let aggregate = sem::Op::Aggregate(sem::AggregateOp {
                node: call.loc,
                limit: 0,
                keys: Vec::new(),
                aggs: vec![sem::Assignment {
                    node: call.loc,
                    lhs: sem::new_this(f.loc, sem::new_chain(&[&name])),
                    rhs: agg,
                }],
            });
            let values = sem::new_values(
                call.loc,
                vec![sem::new_this(call.loc, sem::new_chain(&[&name]))],
            );
            let mut seq = seq;
            seq.push(aggregate);
            seq.push(values);
            return Some((seq, typ));
        }
        if !super::functions::has_bool_result(&name.to_lowercase()) {
            return None;
        }
        let (expr, _) = self.sem_call(call, in_type);
        let narrowed = self.ck_narrow(in_type, &expr);
        Some((
            push(
                seq,
                sem::Op::Filter(sem::FilterOp {
                    node: call.loc,
                    expr,
                }),
            ),
            narrowed,
        ))
    }

    fn agg_func_shortcut(
        &mut self,
        agg: &ast::AggFuncExpr,
        seq: Seq,
        in_type: &Type,
    ) -> (Seq, Type) {
        let name = agg.name.clone();
        let (agg_func, typ) = self.agg_func(
            agg.loc,
            &name,
            agg.expr.as_ref(),
            &agg.params,
            agg.filter.as_ref(),
            agg.distinct,
            in_type,
        );
        let aggregate = sem::Op::Aggregate(sem::AggregateOp {
            node: agg.loc,
            limit: 0,
            keys: Vec::new(),
            aggs: vec![sem::Assignment {
                node: agg_func.node(),
                lhs: sem::new_this(agg.loc, sem::new_chain(&[&name])),
                rhs: agg_func,
            }],
        });
        let values = sem::new_values(
            agg.loc,
            vec![sem::new_this(agg.loc, sem::new_chain(&[&name]))],
        );
        let mut seq = seq;
        seq.push(aggregate);
        seq.push(values);
        (seq, typ)
    }

    fn call_op(&mut self, call: &ast::CallOp, seq: Seq, in_type: &Type) -> (Seq, Type) {
        let decl = match self.lookup_op(&call.name.name) {
            Err(err) => {
                self.error(call.loc, err);
                return (bad_seq(), bad_type());
            }
            Ok(None) => {
                self.error(
                    call.loc,
                    format!("no such user operator: {}", quote(&call.name.name)),
                );
                return (bad_seq(), bad_type());
            }
            Ok(Some(d)) => d,
        };
        if decl.borrow().bad {
            return (bad_seq(), bad_type());
        }
        let in_body = self.has_input(&seq);
        let (ops, typ) =
            self.with_in_body(in_body, |t| t.user_op(call.loc, &decl, &call.args, in_type));
        let mut seq = seq;
        seq.extend(ops);
        (seq, typ)
    }

    pub fn resolve_thunk(&mut self, th: &Thunk, in_type: &Type) -> (sem::Expr, Type) {
        let save = std::mem::replace(&mut self.scope, th.scope.clone());
        let out = self.off_sql_rows(|t| t.expr(&th.expr, in_type));
        self.scope = save;
        out
    }

    pub fn user_op(
        &mut self,
        loc: Loc,
        decl: &Rc<RefCell<OpDecl>>,
        args: &[ast::Expr],
        in_type: &Type,
    ) -> (Seq, Type) {
        let (dast, dscope) = {
            let d = decl.borrow();
            match (&d.ast, &d.scope) {
                (Some(a), Some(s)) => (a.clone(), s.clone()),
                // Go dereferences the nil AST of a bad decl and panics.
                _ => return (bad_seq(), bad_type()),
            }
        };
        let params = &dast.params;
        if params.len() != args.len() {
            let s = |n: usize| if n == 1 { "" } else { "s" };
            self.error(
                loc,
                format!(
                    "{} arg{} provided when operator expects {} arg{}",
                    args.len(),
                    s(args.len()),
                    params.len(),
                    s(params.len())
                ),
            );
            return (bad_seq(), bad_type());
        }
        let key = Arc::as_ptr(&dast) as usize;
        // https://en.wikipedia.org/wiki/42_(number)
        if *self.op_cnt.get(&key).unwrap_or(&0) >= 42 {
            let mut stack = self.op_stack.clone();
            stack.push("etc...".into());
            self.error(loc, super::op_cycle_error(&stack));
            return (bad_seq(), bad_type());
        }
        *self.op_cnt.entry(key).or_insert(0) += 1;
        let mut op_stack_changed = false;
        if self.op_stack.len() < 4 {
            op_stack_changed = true;
            self.op_stack.push(dast.name.name.clone());
        }
        let oldscope = std::mem::replace(&mut self.scope, Scope::new(Some(dscope)));
        let mut out = None;
        for (i, param) in params.iter().enumerate() {
            let th = Thunk {
                name: param.name.clone(),
                expr: args[i].clone(),
                scope: oldscope.clone(),
            };
            if let Err(err) = self.bind_symbol(&param.name, Entry::Thunk(th)) {
                self.error(loc, err);
                out = Some((bad_seq(), bad_type()));
                break;
            }
        }
        let out = match out {
            Some(o) => o,
            None => self.seq(&dast.body, in_type.clone()),
        };
        *self.op_cnt.get_mut(&key).expect("op count") -= 1;
        self.scope = oldscope;
        if op_stack_changed {
            self.op_stack.pop();
        }
        out
    }

    pub fn op_args(&mut self, args: &[ast::OpArg], allowed: &[&str]) -> OpArgs {
        self.op_args_in(args, &Type::NULL, allowed)
    }

    /// opArgsIn is like opArgs but translates expression arguments for input
    /// values of type inType.
    pub fn op_args_in(&mut self, args: &[ast::OpArg], in_type: &Type, allowed: &[&str]) -> OpArgs {
        let mut op_args = OpArgs::new();
        for arg in args {
            match arg {
                ast::OpArg::ArgText(arg) => {
                    let key = arg.key.to_lowercase();
                    if op_args.contains_key(&key) {
                        self.error(arg.loc, format!("duplicate argument {}", quote(&arg.key)));
                        continue;
                    }
                    if !allowed.contains(&key.as_str()) {
                        self.error(arg.loc, format!("unknown argument {}", quote(&arg.key)));
                        continue;
                    }
                    op_args.insert(key, OpArgVal::Text(arg.clone()));
                }
                ast::OpArg::ArgExpr(arg) => {
                    let key = arg.key.to_lowercase();
                    if op_args.contains_key(&key) {
                        self.error(arg.loc, format!("duplicate argument {}", quote(&arg.key)));
                        continue;
                    }
                    if !allowed.contains(&key.as_str()) {
                        self.error(arg.loc, format!("unknown argument {}", quote(&arg.key)));
                        continue;
                    }
                    let (e, _) = self.expr(&arg.value, in_type);
                    op_args.insert(
                        key,
                        OpArgVal::Expr {
                            arg: arg.clone(),
                            expr: e,
                        },
                    );
                }
            }
        }
        op_args
    }

    pub fn text_arg(&mut self, o: &OpArgs, key: &str) -> (String, Loc) {
        match o.get(key) {
            Some(OpArgVal::Text(arg)) => (arg.value.text.clone(), arg.loc),
            Some(OpArgVal::Expr { arg, .. }) => {
                // The PEG parser currently doesn't allow this but this may change.
                // (Go's type assertion here panics on an argExpr.)
                self.error(
                    arg.loc,
                    format!("argument {} must be plain text", quote(key)),
                );
                (String::new(), Loc::default())
            }
            None => (String::new(), Loc::default()),
        }
    }

    pub fn expr_arg(&mut self, o: &OpArgs, key: &str) -> (Option<sem::Expr>, Loc) {
        match o.get(key) {
            Some(OpArgVal::Expr { arg, expr }) => (Some(expr.clone()), arg.loc),
            Some(OpArgVal::Text(arg)) => {
                self.error(
                    arg.loc,
                    format!("argument {} must be expression", quote(key)),
                );
                (None, Loc::default())
            }
            None => (None, Loc::default()),
        }
    }

    pub fn must_eval_string(&mut self, e: &sem::Expr) -> Option<String> {
        let val = self.must_eval(e)?;
        if !val.is_error() && *val.typ.under() == Type::STRING {
            return Some(val.as_string());
        }
        None
    }

    pub fn must_eval_bool(&mut self, input: &ast::Expr) -> Option<bool> {
        let (e, _) = self.expr(input, &Type::NULL);
        let val = self.must_eval(&e)?;
        if *val.typ.under() != Type::BOOL {
            self.error(input.loc(), "expected type bool");
            return None;
        }
        Some(val.as_bool())
    }

    /// maybeEvalString of an expression evaluated for each input value
    /// (see maybe_eval).
    pub fn maybe_eval_string(&mut self, e: &sem::Expr) -> Option<String> {
        let val = self.maybe_eval(e, true)?;
        if *val.typ.under() == Type::STRING {
            return Some(val.as_string());
        }
        None
    }

    pub fn must_eval_positive_integer(&mut self, ae: &ast::Expr) -> i64 {
        let (e, _) = self.expr(ae, &Type::NULL);
        let Some(val) = self.must_eval(&e) else {
            return 0;
        };
        if val.typ.id() > superdb::Primitive::Int128.id() || val.is_null() {
            self.error(ae.loc(), "expected integer");
            return 0;
        }
        let v = val.as_int();
        if v < 0 {
            self.error(ae.loc(), "expected positive integer");
            return 0;
        }
        v
    }

    pub fn must_eval_const(&mut self, e: &sem::Expr) -> sem::Expr {
        match self.must_eval(e) {
            Some(val) => sem::new_literal(e.node(), &val.val, &val.typ, Some(&self.defs)),
            None => sem::Expr::bad(),
        }
    }

    /// unnestExpr translates the expression of an unnest operator and returns it,
    /// its type, and, if the unnest is named or has a with clause, the name of
    /// the field to unnest.
    fn unnest_expr(&mut self, o: &ast::UnnestOp, in_type: &Type) -> (sem::Expr, Type, String) {
        let (e, typ) = self.expr(&o.expr, in_type);
        if o.name.is_none() && o.with.is_empty() {
            return (e, typ, String::new());
        }
        let mut names = HashMap::new();
        let field = self.assigned_field_name("unnest", o.name.as_ref(), &o.expr, &mut names);
        let mut elems = vec![sem::RecordElem::Field(sem::FieldElem {
            node: o.expr.loc(),
            name: field.clone(),
            value: e,
        })];
        let mut fields = vec![Field::new(field.clone(), typ)];
        for a in &o.with {
            let name = self.assigned_field_name("unnest", a.lhs.as_ref(), &a.rhs, &mut names);
            let (val, val_type) = self.expr(&a.rhs, in_type);
            elems.push(sem::RecordElem::Field(sem::FieldElem {
                node: a.rhs.loc(),
                name: name.clone(),
                value: val,
            }));
            fields.push(Field::new(name, val_type));
        }
        let rec = sem::Expr::Record(sem::RecordExpr { node: o.loc, elems });
        match self.sctx.lookup_type_record(fields) {
            Ok(rt) => (rec, rt, field),
            Err(_) => (rec, self.unknown(), field),
        }
    }
}

fn check_put_fields(fields: &[Vec<String>]) -> Result<(), String> {
    for (i, f) in fields.iter().enumerate() {
        if f.is_empty() {
            return Err("left-hand side cannot be 'this' (use 'values' operator)".into());
        }
        for c in &fields[i + 1..] {
            if f == c {
                return Err(format!("multiple assignments to {}", sem::path_string(f)));
            }
            if c.len() > f.len() && c[..f.len()] == f[..] {
                return Err(format!(
                    "conflicting nested assignments to {} and {}",
                    sem::path_string(f),
                    sem::path_string(c)
                ));
            }
            if f.len() > c.len() && f[..c.len()] == c[..] {
                return Err(format!(
                    "conflicting nested assignments to {} and {}",
                    sem::path_string(c),
                    sem::path_string(f)
                ));
            }
        }
    }
    Ok(())
}

/// Go's `expr.CheckRenameField`.
fn check_rename_field(src: &[String], dst: &[String]) -> Result<(), String> {
    if src.len() != dst.len() {
        return Err(format!(
            "left-hand side and right-hand side must have the same depth ({} vs {})",
            sem::path_string(src),
            sem::path_string(dst)
        ));
    }
    for i in 0..src.len().saturating_sub(1) {
        if src[i] != dst[i] {
            return Err(format!(
                "cannot rename {} to {} (differ in {} vs {})",
                sem::path_string(src),
                sem::path_string(dst),
                src[i],
                dst[i]
            ));
        }
    }
    Ok(())
}

/// The errors of Go's `super.NewRecordBuilder`.
fn check_record_builder(fields: &[Vec<String>]) -> Result<(), String> {
    let mut seen_records = HashSet::new();
    let mut infos: Vec<&Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for field in fields {
        if field.is_empty() {
            return Err("empty field path".into());
        }
        let record = &field[..field.len() - 1];
        if record != &current[..] {
            let l = record.len().min(current.len());
            let mut pos = 0;
            while pos < l && record[pos] == current[pos] {
                pos += 1;
            }
            for pos2 in pos..record.len() {
                let recname = record[..pos2 + 1].join(".");
                if !seen_records.insert(recname.clone()) {
                    return Err(format!("fields in record {recname} must be adjacent"));
                }
            }
            current = record.to_vec();
        }
        let is_in = (0..field.len()).any(|i| infos.iter().any(|fi| fi[..] == field[..i + 1]))
            || infos
                .iter()
                .any(|fi| (0..fi.len()).any(|i| fi[..i + 1] == field[..]));
        if is_in {
            return Err(format!("duplicate field: {}", quote(&field.join("."))));
        }
        infos.push(field);
    }
    Ok(())
}

/// containsAgg reports whether e calls an aggregate function.
pub fn contains_agg(e: &sem::Expr) -> bool {
    let mut found = false;
    super::projection::expr_walk(e.clone(), &mut |e| {
        if let sem::Expr::AggFunc(_) = e {
            found = true;
            return (e, true);
        }
        (e, found)
    });
    found
}

fn has_chain_prefix(chain: &superdb_dag::Chain, prefix: &superdb_dag::Chain) -> bool {
    if prefix.len() > chain.len() {
        return false;
    }
    (0..prefix.len()).all(|k| chain[k].id == prefix[k].id)
}

/// A seq of the one op that shares body (see `sem::Op::Shared`), or an
/// empty seq for an empty body (a CTE whose body failed), as Go's is, so
/// checks of a seq's length see what Go's see.
fn shared_seq(body: &Rc<Seq>) -> Seq {
    if body.is_empty() {
        return Seq::new();
    }
    vec![sem::Op::Shared(sem::SharedOp { seq: body.clone() })]
}
