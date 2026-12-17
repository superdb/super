//! Scripts of SQL statements (Go's `runtime/exec/script.go`).

use std::sync::Arc;

use superdb::{Field, Type, Value};
use superdb_compiler::ast::{self, Expr, Op, Seq, Stmt};
use superdb_compiler::optimizer::sortkey::{SortKey, SortKeys};
use superdb_compiler::parser::AST;
use superdb_compiler::semantic::astloc::Located;
use superdb_dag::Which;
use superdb_runtime::context::Context;
use superdb_runtime::error::Error as RtError;
use superdb_runtime::vio::Puller;
use superdb_vector::{Any, Labeled, from_values, to_value, unlabel};

use super::QueryCompiler;
use super::insert::InsertShaper;
use crate::compiler::{ChildContext, Compiler, Query};
use crate::database::Progress;
use crate::error::{Error, ErrorKind, Result};
use crate::root::Root;

/// A query that runs the statements of a script one after the other, each
/// to completion, stopping at the first statement that fails (Go's
/// `Script`).  Each statement except a successful CREATE TABLE or DROP
/// TABLE produces a status record on "main" after any values the
/// statement itself produces (i.e., the results of a query statement).
/// The status record of a failed statement includes its error, which the
/// next pull then returns.
pub struct Script {
    rctx: Arc<Context>,
    compiler: QueryCompiler,
    ast: AST,
    script: Arc<ast::Script>,

    next: usize,
    /// The context of the running query statement.
    qctx: Option<ChildContext>,
    stmt: Option<Stmt>,
    start: i64,
    nvals: u64,
    err: Option<RtError>,
    done: bool,
    /// The output channels whose end-of-channel markers are held back
    /// until the script finishes since later statements may write to
    /// them.
    ended: Vec<String>,

    query: Option<Box<dyn Query>>,
    progress: Progress,
}

impl Script {
    /// Go's `NewScript`: a query running the script of `ast` in `rctx`,
    /// compiling its statements' queries with `compiler`.
    pub fn new(rctx: &Arc<Context>, compiler: QueryCompiler, ast: &AST) -> Script {
        let script = match ast.parsed().as_slice() {
            [Op::Script(s)] => s.clone(),
            _ => Arc::new(ast::Script {
                decls: Vec::new(),
                stmts: Vec::new(),
                loc: ast::Loc::default(),
            }),
        };
        Script {
            rctx: rctx.clone(),
            compiler,
            ast: ast.clone(),
            script,
            next: 0,
            qctx: None,
            stmt: None,
            start: 0,
            nvals: 0,
            err: None,
            done: false,
            ended: Vec::new(),
            query: None,
            progress: Progress::default(),
        }
    }

    fn end_channel(&mut self, label: &str) {
        if !self.ended.iter().any(|l| l == label) {
            self.ended.push(label.to_string());
        }
    }

    fn finish_query(&mut self) {
        if let Some(mut q) = self.query.take() {
            add_progress(&mut self.progress, &q.progress());
            let _ = q.pull(true);
        }
        // Dropping the query's context cancels it.
        self.qctx = None;
    }

    /// The status record of the current statement, with `info` if it
    /// succeeded or else `err`, which the next pull returns.
    fn status(&mut self, info: Option<Value>, err: Option<RtError>) -> Any {
        let stmt = self.stmt.as_ref().expect("a statement");
        let mut fields = vec![
            ("kind", Value::String(stmt_kind(stmt).into())),
            ("stmt", Value::String(self.stmt_text(stmt))),
            ("start", Value::Timestamp(self.start)),
            ("end", Value::Timestamp(now())),
        ];
        match err {
            Some(e) => {
                fields.push(("info", Value::Null));
                fields.push(("error", Value::String(e.message().to_string())));
                self.err = Some(e);
            }
            None => {
                fields.push(("info", info.unwrap_or(Value::Null)));
                fields.push(("error", Value::Null));
            }
        }
        let val = Value::record(fields);
        self.end_channel("main");
        let vec = from_values(&self.rctx.sctx, &[val]).expect("a value");
        Labeled::new(Some(vec), "main").into()
    }

    /// The text of `stmt` in the script's source.
    fn stmt_text(&self, stmt: &Stmt) -> String {
        let text = self.ast.files().text();
        let loc = stmt_loc(stmt);
        let (pos, end) = (loc.pos(), loc.end());
        if pos >= 0
            && (end as usize) < text.len()
            && pos <= end
            && let Some(s) = text.get(pos as usize..end as usize + 1)
        {
            return s.to_string();
        }
        String::new()
    }

    /// Compiles the query body of a statement with the script's
    /// declarations in scope and starts it in `rctx`.
    fn compile(&self, rctx: &Arc<Context>, body: &Seq) -> Result<Box<dyn Query>> {
        let mut seq = body.clone();
        if let Some(first) = self.script.decls.first() {
            let pos = first.loc().pos();
            let end = body.last().map_or(pos, |o| o.loc().end());
            seq = vec![
                ast::ScopeOp {
                    decls: self.script.decls.clone(),
                    body: seq,
                    loc: ast::Loc::new(pos, end),
                }
                .into(),
            ];
        }
        // The semantic pass doesn't modify the AST so the statements may
        // share the script's declarations.
        self.compiler.new_query(rctx, &self.ast.with_seq(seq), 0)
    }

    /// Runs a statement other than a query, returning its info, if it has
    /// any to report.
    fn command(&mut self, stmt: &Stmt) -> Result<Option<Value>> {
        let Some(root) = self.compiler.env().db().cloned() else {
            return Err(Error::other(format!(
                "{} requires a database",
                stmt_name(stmt)
            )));
        };
        match stmt {
            Stmt::CreateTableStmt(s) => self.create_table(&root, s).map(|()| None),
            Stmt::DropTableStmt(s) => drop_table(&root, s).map(|()| None),
            Stmt::InsertStmt(s) => self.insert(&root, s).map(Some),
            Stmt::QueryStmt(_) => Err(Error::other("unknown statement: *ast.QueryStmt")),
        }
    }

    /// Go's `createTable`.
    fn create_table(&self, root: &Root, stmt: &ast::CreateTableStmt) -> Result<()> {
        let name = &stmt.name.text;
        match root.table_id(name) {
            Ok(_) => {
                if stmt.if_not_exists {
                    return Ok(());
                }
                return Err(Error::new(
                    ErrorKind::TableExists,
                    format!("{name}: table already exists"),
                ));
            }
            Err(e) if e.kind() != ErrorKind::TableNotFound => return Err(e),
            Err(_) => {}
        }
        let typ = self.table_type(stmt)?;
        let sort_keys = sort_keys(stmt.order_by.as_ref())?;
        let r = root.create_table(
            name,
            sort_keys,
            0,
            0,
            typ.as_ref(),
            !stmt.columns.is_empty(),
        );
        match r {
            // Another client created the table first.
            Err(e) if stmt.if_not_exists && e.kind() == ErrorKind::TableExists => Ok(()),
            r => r.map(|_| ()),
        }
    }

    /// Go's `tableType`: the type for the table `stmt` creates, which is
    /// the record type of its columns, where a column is nullable unless
    /// it's NOT NULL, or its type.
    fn table_type(&self, stmt: &ast::CreateTableStmt) -> Result<Option<Type>> {
        if let Some(typ) = &stmt.typ {
            return self.eval_type(typ).map(Some);
        }
        if stmt.columns.is_empty() {
            return Ok(None);
        }
        let sctx = &self.rctx.sctx;
        let mut fields = Vec::new();
        for col in &stmt.columns {
            let mut typ = self.eval_type(&col.typ)?;
            if !col.not_null {
                typ = sctx.nullable(&typ);
            }
            fields.push(Field::new(col.name.name.clone(), typ));
        }
        sctx.lookup_type_record(fields)
            .map(Some)
            .map_err(|e| Error::other(e.to_string()))
    }

    /// Go's `evalType`: the type for `typ` with the script's declarations
    /// in scope, from compiling and running "values <typ>".
    fn eval_type(&self, typ: &ast::Type) -> Result<Type> {
        let loc = typ.loc();
        let seq: Seq = vec![
            ast::ValuesOp {
                exprs: vec![Expr::from(ast::TypeValue {
                    value: typ.clone(),
                    loc,
                })],
                loc,
            }
            .into(),
        ];
        let qctx = ChildContext::new(&self.rctx);
        let mut q = self.compile(qctx.ctx(), &seq)?;
        let r = q.pull(false);
        let _ = q.pull(true);
        let vec = r?;
        let vec = vec.as_ref().and_then(|v| unlabel(v).0);
        let Some(vec) = vec.filter(|v| v.len() == 1) else {
            return Err(Error::other(
                "internal error: type did not evaluate to a single value",
            ));
        };
        let val = to_value(vec, 0).map_err(|e| Error::other(e.to_string()))?;
        match val {
            Value::Type(ref t) => self
                .rctx
                .sctx
                .translate_type(t)
                .map_err(|e| Error::other(e.to_string())),
            v => Err(Error::other(format!(
                "not a type: {}",
                superdb::sup::format_value(&v)
            ))),
        }
    }

    /// Go's `insert`.
    fn insert(&mut self, root: &Root, stmt: &ast::InsertStmt) -> Result<Value> {
        let name = &stmt.table.text;
        let sctx = &self.rctx.sctx;
        let id = root.table_id(name)?;
        let table = root.open_table(id)?;
        let constraint = table.type_constraint(sctx)?;
        let cols: Vec<String> = stmt.columns.iter().map(|c| c.name.clone()).collect();
        let shaper = if !cols.is_empty() || is_sql(&stmt.body) {
            InsertShaper::new(&self.rctx, constraint.as_ref(), cols).map_err(Error::other)?
        } else {
            None
        };
        let qctx = ChildContext::new(&self.rctx);
        let mut q = self.compile(qctx.ctx(), &stmt.body)?;
        let r = self.load(&table, &mut q, shaper);
        add_progress(&mut self.progress, &q.progress());
        let _ = q.pull(true);
        let (n, commit) = r?;
        Ok(Value::record([
            ("table", Value::String(name.clone())),
            ("values", Value::Uint64(n)),
            ("commit", Value::Uuid(commit.0)),
        ]))
    }

    /// Loads the values of an INSERT's query into the table's main branch,
    /// returning the number of values and the commit (nil if there were
    /// none).
    fn load(
        &self,
        table: &crate::table::Table,
        q: &mut Box<dyn Query>,
        shaper: Option<InsertShaper>,
    ) -> Result<(u64, superdb_dag::Uuid)> {
        let mut unlabeler = Unlabeler { parent: q.as_mut() };
        let mut counter = Counter {
            parent: &mut unlabeler,
            n: 0,
        };
        let branch = table.open_branch_by_name("main")?;
        let r = match shaper {
            Some(shaper) => {
                let mut shaped = shaper.puller(&mut counter);
                branch.load(&self.rctx, &mut shaped, "", "", "")
            }
            None => branch.load(&self.rctx, &mut counter, "", "", ""),
        };
        let commit = match r {
            Ok(commit) => commit,
            Err(e) if e.kind() == ErrorKind::EmptyTransaction => superdb_dag::Uuid::default(),
            Err(e) => return Err(e),
        };
        Ok((counter.n, commit))
    }
}

/// Go's `dropTable`.
fn drop_table(root: &Root, stmt: &ast::DropTableStmt) -> Result<()> {
    let id = match root.table_id(&stmt.name.text) {
        Ok(id) => id,
        Err(e) if stmt.if_exists && e.kind() == ErrorKind::TableNotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    root.remove_table(id)
}

fn add_progress(p: &mut Progress, q: &Progress) {
    p.bytes_scanned += q.bytes_scanned;
    p.values_scanned += q.values_scanned;
    p.frames_scanned += q.frames_scanned;
    p.frames_skipped_search_filter += q.frames_skipped_search_filter;
    p.frames_skipped_meta_filter += q.frames_skipped_meta_filter;
    p.frames_skipped_data_filter += q.frames_skipped_data_filter;
    p.values_skipped_data_filter += q.values_skipped_data_filter;
    p.meta_bytes_loaded += q.meta_bytes_loaded;
    p.data_bytes_loaded += q.data_bytes_loaded;
    p.type_bytes_loaded += q.type_bytes_loaded;
}

/// The time now in nanoseconds since the Unix epoch (Go's `nano.Now`).
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

fn stmt_loc(stmt: &Stmt) -> ast::Loc {
    match stmt {
        Stmt::QueryStmt(s) => s.loc,
        Stmt::CreateTableStmt(s) => s.loc,
        Stmt::DropTableStmt(s) => s.loc,
        Stmt::InsertStmt(s) => s.loc,
    }
}

/// Go's `stmtKind`.
fn stmt_kind(stmt: &Stmt) -> &'static str {
    match stmt {
        Stmt::QueryStmt(_) => "query",
        Stmt::CreateTableStmt(_) => "create_table",
        Stmt::DropTableStmt(_) => "drop_table",
        Stmt::InsertStmt(_) => "insert",
    }
}

/// Go's `stmtName`.
fn stmt_name(stmt: &Stmt) -> &'static str {
    match stmt {
        Stmt::QueryStmt(_) => "*ast.QueryStmt",
        Stmt::CreateTableStmt(_) => "CREATE TABLE",
        Stmt::DropTableStmt(_) => "DROP TABLE",
        Stmt::InsertStmt(_) => "INSERT",
    }
}

/// Go's `sortKeys`: the sort keys of a CREATE TABLE's ORDER BY.
fn sort_keys(order_by: Option<&ast::SQLOrderBy>) -> Result<SortKeys> {
    let Some(order_by) = order_by else {
        return Ok(SortKeys::new());
    };
    let mut keys = SortKeys::new();
    for e in &order_by.exprs {
        let Some(path) = expr_to_path(&e.expr) else {
            return Err(Error::other(
                "ORDER BY of CREATE TABLE must be a field path",
            ));
        };
        if e.nulls.is_some() {
            return Err(Error::other(
                "NULLS FIRST and NULLS LAST are not supported in ORDER BY of CREATE TABLE",
            ));
        }
        let which = match &e.order {
            Some(id) if id.name == "desc" => Which::Desc,
            _ => Which::Asc,
        };
        keys.push(SortKey::new(which, path));
    }
    Ok(keys)
}

/// Go's `exprToPath`.
fn expr_to_path(e: &Expr) -> Option<Vec<String>> {
    match e {
        Expr::IDExpr(e) => Some(vec![e.id.name.clone()]),
        Expr::BinaryExpr(e) if e.op == "." => {
            let mut lhs = expr_to_path(&e.lhs)?;
            let Expr::IDExpr(rhs) = &e.rhs else {
                return None;
            };
            lhs.push(rhs.id.name.clone());
            Some(lhs)
        }
        _ => None,
    }
}

/// Go's `isSQL`: whether `seq` is a SQL query, whose result columns are
/// assigned positionally to the columns of an INSERT.
fn is_sql(seq: &Seq) -> bool {
    match seq.as_slice() {
        [Op::SQLOp(_)] => true,
        [Op::ScopeOp(op)] => is_sql(&op.body),
        _ => false,
    }
}

impl Puller for Script {
    fn pull(&mut self, done: bool) -> superdb_runtime::Result<Option<Any>> {
        if done {
            self.finish_query();
            self.done = true;
            self.rctx.cancel();
            return Ok(None);
        }
        loop {
            if let Some(err) = self.err.take() {
                self.done = true;
                return Err(err);
            }
            if self.done {
                return Ok(None);
            }
            if let Some(q) = &mut self.query {
                let vec = match q.pull(false) {
                    Ok(vec) => vec,
                    Err(e) => {
                        self.finish_query();
                        return Ok(Some(self.status(None, Some(e))));
                    }
                };
                if let Some(vec) = vec {
                    match &vec {
                        Any::Labeled(l) => {
                            let Some(any) = &l.any else {
                                let label = l.label.clone();
                                self.end_channel(&label);
                                continue;
                            };
                            if l.label == "main" {
                                self.nvals += u64::from(any.len());
                            }
                        }
                        Any::Control(_) => {}
                        v => self.nvals += u64::from(v.len()),
                    }
                    return Ok(Some(vec));
                }
                self.finish_query();
                if let Err(e) = self.rctx.err() {
                    return Ok(Some(self.status(None, Some(e))));
                }
                let info = Value::record([("values", Value::Uint64(self.nvals))]);
                return Ok(Some(self.status(Some(info), None)));
            }
            if self.next >= self.script.stmts.len() {
                if !self.ended.is_empty() {
                    let label = self.ended.remove(0);
                    return Ok(Some(Labeled::new(None, label).into()));
                }
                self.done = true;
                return Ok(None);
            }
            if let Err(e) = self.rctx.err() {
                self.done = true;
                return Err(e);
            }
            let stmt = self.script.stmts[self.next].clone();
            self.next += 1;
            self.stmt = Some(stmt.clone());
            self.start = now();
            self.nvals = 0;
            match &stmt {
                Stmt::QueryStmt(s) => {
                    let qctx = ChildContext::new(&self.rctx);
                    match self.compile(qctx.ctx(), &s.body) {
                        Ok(q) => {
                            self.query = Some(q);
                            self.qctx = Some(qctx);
                        }
                        Err(e) => return Ok(Some(self.status(None, Some(e.into())))),
                    }
                }
                stmt => match self.command(stmt) {
                    // A command with nothing to report (i.e., a successful
                    // CREATE TABLE or DROP TABLE) produces no status record.
                    Ok(None) => continue,
                    Ok(Some(info)) => return Ok(Some(self.status(Some(info), None))),
                    Err(e) => return Ok(Some(self.status(None, Some(e.into())))),
                },
            }
        }
    }
}

impl Query for Script {
    fn progress(&self) -> Progress {
        let mut p = self.progress;
        if let Some(q) = &self.query {
            add_progress(&mut p, &q.progress());
        }
        p
    }
}

/// Returns the values of its parent without channel labels and drops
/// control vectors and end-of-channel markers (Go's `unlabeler`).
struct Unlabeler<'a> {
    parent: &'a mut dyn Query,
}

impl Puller for Unlabeler<'_> {
    fn pull(&mut self, done: bool) -> superdb_runtime::Result<Option<Any>> {
        loop {
            let Some(vec) = self.parent.pull(done)? else {
                return Ok(None);
            };
            if matches!(vec, Any::Control(_)) {
                continue;
            }
            if let (Some(v), _) = unlabel(&vec) {
                return Ok(Some(v.clone()));
            }
        }
    }
}

/// Counts the values its parent returns (Go's `counter`).
struct Counter<'a> {
    parent: &'a mut dyn Puller,
    n: u64,
}

impl Puller for Counter<'_> {
    fn pull(&mut self, done: bool) -> superdb_runtime::Result<Option<Any>> {
        let r = self.parent.pull(done);
        if let Ok(Some(vec)) = &r {
            self.n += u64::from(vec.len());
        }
        r
    }
}
