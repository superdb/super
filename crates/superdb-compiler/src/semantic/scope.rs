//! Go: `compiler/semantic/scope.go`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use superdb::Type;

use super::package::PackageRef;
use super::schema::RelScope;
use super::sem::{self, Node};
use super::sql::SqlCte;
use super::{OpDecl, Translator, bad_type};
use crate::ast;

pub type ScopeRef = Rc<RefCell<Scope>>;

/// A pragma's value (Go's `any`).
#[derive(Clone, Copy, Debug)]
pub enum Pragma {
    Int(i64),
    Bool(bool),
}

pub struct Scope {
    pub parent: Option<ScopeRef>,
    pub pragmas: HashMap<String, Pragma>,
    pub symbols: HashMap<String, Entry>,
    pub ctes: HashMap<String, Rc<RefCell<SqlCte>>>,
    pub sql: Option<RelScope>,
    /// The package whose declarations are in this scope (an index in the AST's
    /// packages).
    pub package: Option<usize>,
}

/// Drops the chain of parents iteratively: a scope per level of nesting
/// would otherwise drop recursively and overflow the stack on deep queries.
impl Drop for Scope {
    fn drop(&mut self) {
        let mut next = self.parent.take();
        while let Some(rc) = next {
            match Rc::try_unwrap(rc) {
                Ok(cell) => next = cell.into_inner().parent.take(),
                // Someone else holds the parent, which drops it later.
                Err(_) => break,
            }
        }
    }
}

/// What a symbol is bound to (Go's `entry.ref`).
#[derive(Clone)]
pub enum Entry {
    OpDecl(Rc<RefCell<OpDecl>>),
    QueryDecl(Rc<RefCell<QueryDecl>>),
    /// A function declaration's ID.
    FuncDecl(String),
    FuncParamValue,
    FuncParamLambda {
        param: String,
        id: String,
    },
    ConstDecl(Rc<RefCell<ConstDecl>>),
    Thunk(Thunk),
    Expr(sem::Expr),
    Package(PackageRef),
}

/// Go's `constDecl`.
pub struct ConstDecl {
    pub decl: Arc<ast::ConstDecl>,
    pub expr: Option<sem::Expr>,
    pub scope: ScopeRef,
    pub pending: bool,
}

/// Go's `queryDecl`.
pub struct QueryDecl {
    pub decl: Arc<ast::QueryDecl>,
    pub body: Option<sem::Seq>,
    pub typ: Option<Type>,
    pub scope: ScopeRef,
    pub pending: bool,
}

/// Go's `thunk`: an operator argument bound to an operator's parameter.
#[derive(Clone)]
pub struct Thunk {
    pub name: String,
    pub expr: ast::Expr,
    pub scope: ScopeRef,
}

impl Scope {
    pub fn new(parent: Option<ScopeRef>) -> ScopeRef {
        Rc::new(RefCell::new(Scope {
            parent,
            pragmas: HashMap::new(),
            symbols: HashMap::new(),
            ctes: HashMap::new(),
            sql: None,
            package: None,
        }))
    }

    pub fn bind_symbol(&mut self, name: &str, e: Entry) -> Result<(), String> {
        if self.symbols.contains_key(name) {
            return Err(format!("symbol {} redefined", quote(name)));
        }
        self.symbols.insert(name.to_string(), e);
        Ok(())
    }
}

/// Go's `%q` for a string.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\u{b}' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if is_go_printable(c) => out.push(c),
            c if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out.push('"');
    out
}

fn no_column(path: &[String]) -> String {
    format!(
        "column {} does not exist in table {}",
        quote(&path[1]),
        quote(&path[0])
    )
}

fn is_go_printable(c: char) -> bool {
    // An approximation of Go's strconv.IsPrint.
    !(c.is_control() || (('\u{80}'..='\u{9f}').contains(&c)) || c == '\u{ad}')
}

pub fn scope_lookup_entry(s: &ScopeRef, name: &str) -> Option<Entry> {
    let mut scope = Some(s.clone());
    while let Some(sc) = scope {
        let b = sc.borrow();
        if let Some(e) = b.symbols.get(name) {
            return Some(e.clone());
        }
        scope = b.parent.clone();
    }
    None
}

pub fn scope_lookup_pragma(s: &ScopeRef, name: &str) -> Option<Pragma> {
    let mut scope = Some(s.clone());
    while let Some(sc) = scope {
        let b = sc.borrow();
        if let Some(p) = b.pragmas.get(name) {
            return Some(*p);
        }
        scope = b.parent.clone();
    }
    None
}

impl Translator {
    pub fn bind_symbol(&mut self, name: &str, e: Entry) -> Result<(), String> {
        self.scope.borrow_mut().bind_symbol(name, e)
    }

    pub fn sql_scope(&self) -> Option<RelScope> {
        self.scope.borrow().sql.clone()
    }

    /// Calls f, which translates expressions evaluated on the rows of s, with
    /// the SQL scope set to s.
    pub fn with_sql_scope<T>(&mut self, s: RelScope, f: impl FnOnce(&mut Self) -> T) -> T {
        self.swap_sql_scope(Some(s), true, f)
    }

    /// Calls f, which translates a query, whose expressions aren't evaluated
    /// on the rows of the SQL scope around it.
    pub fn off_sql_rows<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let save = std::mem::replace(&mut self.on_sql_rows, false);
        let out = f(self);
        self.on_sql_rows = save;
        out
    }

    /// Calls f with the SQL scope set to sql.  on_rows is whether f translates
    /// expressions evaluated on its rows.
    pub fn swap_sql_scope<T>(
        &mut self,
        sql: Option<RelScope>,
        on_rows: bool,
        f: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let scope = self.scope.clone();
        let sql = std::mem::replace(&mut scope.borrow_mut().sql, sql);
        let on_rows = std::mem::replace(&mut self.on_sql_rows, on_rows);
        let out = f(self);
        self.on_sql_rows = on_rows;
        scope.borrow_mut().sql = sql;
        out
    }

    pub fn lookup_entry(&self, name: &str) -> Option<Entry> {
        scope_lookup_entry(&self.scope, name)
    }

    pub fn lookup_pragma(&self, name: &str) -> Option<Pragma> {
        scope_lookup_pragma(&self.scope, name)
    }

    pub fn lookup_op(&self, name: &str) -> Result<Option<Rc<RefCell<OpDecl>>>, String> {
        match self.lookup_entry(name) {
            Some(Entry::OpDecl(d)) => Ok(Some(d)),
            Some(_) => Err(format!(
                "symbol {} is not bound to an operator",
                quote(name)
            )),
            None => Ok(None),
        }
    }

    pub fn lookup_query(&mut self, name: &str) -> Option<(sem::Seq, Type)> {
        if let Some(Entry::QueryDecl(d)) = self.lookup_entry(name) {
            return self.resolve_query_decl(&d);
        }
        None
    }

    pub fn lookup_expr(
        &mut self,
        loc: Node,
        name: &str,
        in_type: &Type,
    ) -> Option<(sem::Expr, Type)> {
        let entry = self.lookup_entry(name)?;
        // function parameters hide exteral definitions as you don't
        // want the this.param ref to be overriden by a const etc.
        match entry {
            Entry::FuncDecl(_) | Entry::FuncParamValue | Entry::OpDecl(_) => None,
            Entry::FuncParamLambda { id, .. } => {
                // See Go's comment: a function value passed as a lambda
                // argument becomes a sem.FuncRef for the resolver.
                Some((
                    sem::Expr::FuncRef(sem::FuncRef { node: loc, id }),
                    self.unknown(),
                ))
            }
            Entry::ConstDecl(c) => {
                let e = self.resolve_const_decl(&c);
                let typ = self.ck_expr(in_type, &e);
                Some((e, typ))
            }
            Entry::Thunk(th) => Some(self.resolve_thunk(&th, in_type)),
            Entry::QueryDecl(_) => {
                // Go panics on this type assertion (entry.ref.(sem.Expr)).
                // Treat a named query as not an expression.
                None
            }
            Entry::Expr(e) => {
                let typ = self.ck_expr(in_type, &e);
                Some((e, typ))
            }
            Entry::Package(_) => {
                if self.is_named_table(name) {
                    return None;
                }
                self.error(
                    loc,
                    format!("package {} cannot be used as a value", quote(name)),
                );
                Some((sem::Expr::bad(), self.unknown()))
            }
        }
    }

    /// Returns the decl ID of a function declared with the given name in
    /// this scope or a function value passed as a lambda parameter and bound
    /// to formal parameter with the given name.
    pub fn lookup_func_decl_or_param(&self, name: &str) -> Result<String, String> {
        match self.lookup_entry(name) {
            None => Ok(String::new()),
            Some(Entry::FuncDecl(id)) => Ok(id),
            Some(Entry::FuncParamLambda { id, .. }) => Ok(id),
            Some(_) => Err(format!("{} is not bound to a function", quote(name))),
        }
    }

    pub fn resolve_this(&mut self, n: Node, in_type: &Type) -> (sem::Expr, Type) {
        if let Some(sql) = self.sql_scope() {
            let e = sql.this(n, Vec::new());
            let typ = self.ck_expr(in_type, &e);
            return (e, typ);
        }
        self.error(n, "cannot reference 'this' in this context");
        (sem::Expr::bad(), bad_type())
    }

    /// resolve paths based on SQL semantics in order of precedence
    /// and replace with dag path with schemafied semantics.
    /// In the case of unqualified col ref, check that it is not ambiguous
    /// when there are multiple tables (i.e., from joins).
    pub fn resolve(&mut self, n: Node, path: &[String], in_type: &Type) -> (sem::Expr, Type) {
        let scope = self.sql_scope().expect("resolve outside SQL scope");
        assert!(!path.is_empty());
        let mut input_first = false;
        if let Some(Pragma::Bool(b)) = self.lookup_pragma("pg") {
            input_first = b;
        }
        if let RelScope::Select(sch) = &scope {
            let col = {
                let s = sch.borrow();
                if s.out.is_some() && s.is_grouped() {
                    s.columns
                        .iter()
                        .find(|c| c.name == path[0])
                        .and_then(|c| c.sem_expr.clone())
                } else {
                    None
                }
            };
            if let Some(ce) = col {
                let e = extend(n, ce, &path[1..]);
                let typ = self.ck_expr(in_type, &e);
                return (e, typ);
            }
            let lateral = sch.borrow().lateral;
            if lateral
                && !input_first
                && let Some((e, _)) = self.resolve_lateral_column(sch, &path[0], in_type)
            {
                let e = extend(n, e, &path[1..]);
                let typ = self.ck_expr(in_type, &e);
                return (e, typ);
            }
        }
        let (out, dyn_, err) = scope.resolve_unqualified(&path[0]);
        if let Some(err) = err {
            self.error(n, err);
            return (sem::Expr::bad(), self.unknown());
        }
        if let Some(out) = out {
            if dyn_ {
                // Make sure there's not a table with the same name as the column name.
                let (_, tdyn, err) = scope.resolve_table(n, &path[0], Vec::new());
                if err.is_some() && tdyn {
                    self.error(
                        n,
                        format!(
                            "cannot use unqualified reference {} when table of same name is in scope (consider qualified reference)",
                            quote(&path[0])
                        ),
                    );
                    return (sem::Expr::bad(), self.unknown());
                }
            }
            let mut p = out;
            p.extend(path[1..].iter().cloned());
            let this = sem::new_this(n, sem::new_chain_nullish(&p));
            let typ = self.ck_this(n, &this, in_type);
            return (this, typ);
        }
        if let RelScope::Select(sch) = &scope {
            let lateral = sch.borrow().lateral;
            if lateral
                && input_first
                && let Some((e, _)) = self.resolve_lateral_column(sch, &path[0], in_type)
            {
                let e = extend(n, e, &path[1..]);
                let typ = self.ck_expr(in_type, &e);
                return (e, typ);
            }
        }
        if path.len() == 1 {
            // Single identifier didn't resolve to column so let's see if there's
            // a table with this name and return an expression capturing the
            // rows as single-column records.
            let (out, _, err) = scope.resolve_table(n, &path[0], Vec::new());
            if let Some(err) = err {
                self.error(n, err);
                return (sem::Expr::bad(), self.unknown());
            }
            if let Some(out) = out {
                let typ = self.ck_expr(in_type, &out);
                return (out, typ);
            }
        } else if let Some(out) = self.resolve_qualified(n, &scope, path, in_type) {
            return out;
        }
        self.error(n, format!("{} is not a column or table", quote(&path[0])));
        (sem::Expr::bad(), self.unknown())
    }

    /// Resolves a qualified reference (table.col).  Returns None if scope has
    /// no such table.
    fn resolve_qualified(
        &mut self,
        n: Node,
        scope: &RelScope,
        path: &[String],
        in_type: &Type,
    ) -> Option<(sem::Expr, Type)> {
        let (out, err) = scope.resolve_qualified(&path[0], &path[1]);
        if let Some(err) = err {
            self.error(n, err);
            return Some((sem::Expr::bad(), self.unknown()));
        }
        if let Some(out) = out {
            let mut p = out;
            p.extend(path[2..].iter().cloned());
            let this = sem::new_this(n, sem::new_chain_nullish(&p));
            let typ = self.ck_this(n, &this, in_type);
            return Some((this, typ));
        }
        if scope.resolve_table(n, &path[0], Vec::new()).0.is_some() {
            self.error(n, no_column(path));
            return Some((sem::Expr::bad(), self.unknown()));
        }
        None
    }

    /// Reports whether name is declared as something that hides a table, i.e., that
    /// an expression can refer to by name (see lookup_expr).
    pub fn hides_table(&self, name: &str) -> bool {
        !matches!(
            self.lookup_entry(name),
            None | Some(Entry::FuncDecl(_) | Entry::FuncParamValue | Entry::OpDecl(_))
        )
    }

    /// Resolves table.col when table is both a declared name and the name that the
    /// query gives to a table in scope.  A name taken from a file's doesn't count,
    /// since a dynamic table doesn't get one.  SQL scopes don't span pipe operators
    /// or nested declarations, so there table.col refers to the declaration.
    pub fn resolve_named_table(
        &mut self,
        n: Node,
        table: &str,
        col: &str,
        in_type: &Type,
    ) -> Option<(sem::Expr, Type)> {
        if !self.on_sql_rows {
            return None;
        }
        let scope = self.sql_scope()?;
        if !self.hides_table(table) || !scope.has_named_table(table) {
            return None;
        }
        let path = [table.to_string(), col.to_string()];
        self.resolve_qualified(n, &scope, &path, in_type)
            .or_else(|| {
                // An outer query's table doesn't have the column.
                self.error(n, no_column(&path));
                Some((sem::Expr::bad(), self.unknown()))
            })
    }

    pub fn resolve_lateral_column(
        &mut self,
        scope: &Rc<RefCell<super::schema::SelectScope>>,
        col: &str,
        in_type: &Type,
    ) -> Option<(sem::Expr, Type)> {
        let ast_expr = {
            let s = scope.borrow();
            if !s.lateral {
                // lateral columns available only inside select bodies
                return None;
            }
            s.columns
                .iter()
                .find(|c| c.lateral && c.name == col)
                .map(|c| c.ast_expr.clone())
        };
        let ast_expr = ast_expr?;
        scope.borrow_mut().lateral = false;
        let (e, typ) = self.expr(&ast_expr, in_type);
        scope.borrow_mut().lateral = true;
        // Go returns the expression even when it's nil (a bad expression is
        // never nil there).
        Some((e, typ))
    }

    pub fn index_base(&self) -> i64 {
        match self.lookup_pragma("index_base") {
            Some(Pragma::Int(v)) => v,
            _ => 0,
        }
    }
}

pub fn extend(n: Node, e: sem::Expr, rest: &[String]) -> sem::Expr {
    if rest.is_empty() {
        return e;
    }
    if let sem::Expr::This(this) = &e {
        let mut chain = this.chain.clone();
        chain.extend(sem::new_chain_nullish(rest));
        return sem::new_this(n, chain);
    }
    let mut out = sem::Expr::Dot(sem::DotExpr {
        node: n,
        lhs: Box::new(e),
        rhs: rest[0].clone(),
        noneish: false,
        nullish: false,
    });
    for f in &rest[1..] {
        out = sem::Expr::Dot(sem::DotExpr {
            node: n,
            lhs: Box::new(out),
            rhs: f.clone(),
            noneish: false,
            nullish: true,
        });
    }
    out
}
