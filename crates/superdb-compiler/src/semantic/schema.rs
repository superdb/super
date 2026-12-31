//! Relational scopes for SQL name resolution.
//!
//! Go: `compiler/semantic/schema.go`.  Go's `relScope` interface is the
//! [`RelScope`] enum; a `relTable` is its `Dynamic` or `Static` variant and
//! a `tableScope` its `Select` or `Static` variant.  Go's `badTable`
//! sentinel is a static table with `bad` set.

use std::cell::RefCell;
use std::rc::Rc;

use superdb::{Context, Field, Type};

use super::coerce::Wrapped;
use super::scope::quote;
use super::sem::{self, Node};
use super::sql::{Column, ExprLoc, agg_tmp, group_tmp};
use super::untyped::{ScopeError, Why};
use super::{Translator, is_bad_type};

pub type Path = Vec<String>;

#[derive(Clone)]
pub enum RelScope {
    Dynamic(Rc<DynamicTable>),
    Join(Rc<JoinScope>),
    JoinUsing(Rc<JoinUsingScope>),
    Select(Rc<RefCell<SelectScope>>),
    Static(Rc<StaticTable>),
    Subquery(Rc<SubqueryScope>),
}

/// A chain of joins nests scopes as deep as the chain, so a scope deep in
/// the stack is dropped on a new segment.
impl Drop for RelScope {
    fn drop(&mut self) {
        if super::stack_low() {
            let deep = std::mem::replace(self, RelScope::Dynamic(Rc::default()));
            stacker::grow(super::STACK_SEGMENT, move || drop(deep));
        }
    }
}

#[derive(Clone, Default)]
pub struct DynamicTable {
    pub table: String,
    /// Whether the query names the table, i.e., the name isn't taken from a file's.
    /// For a database table without an alias, it's set only if the name is also that
    /// of a declaration.
    pub named: bool,
    pub why: Rc<Why>,
}

pub struct JoinScope {
    pub left: RelScope,
    pub right: RelScope,
}

/// joinUsingScope specializes the joinScope so that * expansion
/// follows the ANSI standard by eliminating the duplicate using columns
/// from both sides and putting those columns in the leftmost positions.
pub struct JoinUsingScope {
    pub join: Rc<JoinScope>,
    pub columns: Vec<String>,
}

/// Schema of selectScope is...
/// {in:<input>,out:<projection>} for non-grouped
/// {g:{k0,k1,...,a0,a1,...},out:<projection>} for grouped
pub struct SelectScope {
    pub in_: RelScope,
    pub agg_ok: bool,
    pub grouped: bool,
    pub aggs: Vec<sem::AggFunc>,
    pub agg_types: Vec<Type>,
    pub groupings: Vec<ExprLoc>,
    pub group_by_loc: Option<Node>,
    pub columns: Vec<Column>,
    pub lateral: bool,
    pub out: Option<Rc<StaticTable>>,
}

#[derive(Clone, Default)]
pub struct StaticTable {
    pub table: String,
    /// Whether the query names the table, i.e., the name isn't taken from a file's.
    /// For a database table without an alias, it's set only if the name is also that
    /// of a declaration.
    pub named: bool,
    /// A record type (Go's `*super.TypeRecord`), nil only for the bad table.
    pub typ: Option<Type>,
    pub bad: bool,
}

pub struct SubqueryScope {
    pub outer: RelScope,
    pub inner: RelScope,
}

pub fn bad_table() -> Rc<StaticTable> {
    Rc::new(StaticTable {
        bad: true,
        ..StaticTable::default()
    })
}

pub fn bad_rel() -> RelScope {
    RelScope::Static(bad_table())
}

fn prepend(head: &str, mut p: Path) -> Path {
    p.insert(0, head.to_string());
    p
}

fn with(path: &[String], s: &str) -> Path {
    let mut p = path.to_vec();
    p.push(s.to_string());
    p
}

impl StaticTable {
    pub fn fields(&self) -> &[Field] {
        self.typ.as_ref().and_then(|t| t.fields()).unwrap_or(&[])
    }

    pub fn width(&self) -> usize {
        self.fields().len()
    }

    fn has(&self, col: &str) -> bool {
        self.fields().iter().any(|f| f.name == col)
    }
}

impl SelectScope {
    pub fn new(in_: RelScope) -> SelectScope {
        SelectScope {
            in_,
            agg_ok: false,
            grouped: false,
            aggs: Vec::new(),
            agg_types: Vec::new(),
            groupings: Vec::new(),
            group_by_loc: None,
            columns: Vec::new(),
            lateral: false,
            out: None,
        }
    }

    pub fn is_grouped(&self) -> bool {
        !self.aggs.is_empty() || !self.groupings.is_empty()
    }

    pub fn g_type(&self, sctx: &Context) -> Type {
        let mut fields = Vec::new();
        for (k, e) in self.groupings.iter().enumerate() {
            fields.push(Field::new(group_tmp(k), e.typ.clone()));
        }
        for (k, t) in self.agg_types.iter().enumerate().take(self.aggs.len()) {
            fields.push(Field::new(agg_tmp(k), t.clone()));
        }
        sctx.must_lookup_type_record(fields)
    }
}

impl DynamicTable {
    /// The error of what needs the table's columns.
    pub fn untyped(&self) -> ScopeError {
        ScopeError::Untyped {
            why: self.why.clone(),
            join: false,
        }
    }
}

impl RelScope {
    pub fn is_bad(&self) -> bool {
        matches!(self, RelScope::Static(s) if s.bad)
    }

    pub fn is_dynamic(&self) -> bool {
        matches!(self, RelScope::Dynamic(_))
    }

    /// Records that the query names a table.
    pub fn with_named(&self) -> RelScope {
        match self {
            RelScope::Dynamic(d) => RelScope::Dynamic(Rc::new(DynamicTable {
                named: true,
                ..(**d).clone()
            })),
            RelScope::Static(s) => RelScope::Static(Rc::new(StaticTable {
                named: true,
                ..(**s).clone()
            })),
            _ => panic!("with_named on a non-table"),
        }
    }

    /// Reports whether the query names a table with the given name.
    pub fn has_named_table(&self, table: &str) -> bool {
        super::grow(|| match self {
            RelScope::Dynamic(d) => d.named && d.table == table,
            RelScope::Join(j) => j.left.has_named_table(table) || j.right.has_named_table(table),
            RelScope::JoinUsing(j) => {
                j.join.left.has_named_table(table) || j.join.right.has_named_table(table)
            }
            RelScope::Select(s) => s.borrow().in_.has_named_table(table),
            RelScope::Static(s) => s.named && s.table == table,
            RelScope::Subquery(s) => {
                s.inner.has_named_table(table) || s.outer.has_named_table(table)
            }
        })
    }

    pub fn resolve_qualified(&self, table: &str, col: &str) -> (Option<Path>, Option<ScopeError>) {
        super::grow(|| match self {
            RelScope::Dynamic(d) => {
                if d.table == table {
                    return (Some(vec![col.to_string()]), None);
                }
                (None, None)
            }
            RelScope::Join(j) => j.resolve_qualified(table, col),
            RelScope::JoinUsing(j) => j.join.resolve_qualified(table, col),
            RelScope::Select(s) => {
                let s = s.borrow();
                let (path, err) = s.in_.resolve_qualified(table, col);
                if let Some(path) = path {
                    return (Some(prepend("in", path)), None);
                }
                (None, err)
            }
            RelScope::Static(s) => {
                if s.bad {
                    return (None, None);
                }
                if s.table == table && s.has(col) {
                    return (Some(vec![col.to_string()]), None);
                }
                (None, None)
            }
            RelScope::Subquery(s) => {
                let (path, err) = s.inner.resolve_qualified(table, col);
                if err.is_some() {
                    return (None, err);
                }
                if path.is_some() {
                    return (path, None);
                }
                let (path, err) = s.outer.resolve_qualified(table, col);
                if err.is_some() {
                    return (None, err);
                }
                if path.is_some() {
                    return (
                        None,
                        Some("correlated subqueries not currently supported".into()),
                    );
                }
                (None, None)
            }
        })
    }

    pub fn resolve_unqualified(&self, col: &str) -> (Option<Path>, bool, Option<ScopeError>) {
        super::grow(|| {
            match self {
                RelScope::Dynamic(_) => (Some(vec![col.to_string()]), true, None),
                RelScope::Join(j) => j.resolve_unqualified(col),
                RelScope::JoinUsing(j) => {
                    if j.columns.iter().any(|c| c == col) {
                        // avoid ambiguous column reference and return arbitrarily return left side
                        let (left, dyn_, err) = j.join.left.resolve_unqualified(col);
                        if err.is_some() {
                            return (None, dyn_, err);
                        }
                        return (Some(prepend("left", left.unwrap_or_default())), dyn_, None);
                    }
                    j.join.resolve_unqualified(col)
                }
                RelScope::Select(s) => {
                    let s = s.borrow();
                    if let Some(out) = &s.out
                        && !s.is_grouped()
                    {
                        let (path, dyn_, err) =
                            RelScope::Static(out.clone()).resolve_unqualified(col);
                        if err.is_some() {
                            return (None, false, err);
                        }
                        if let Some(path) = path {
                            return (Some(prepend("out", path)), dyn_, None);
                        }
                    }
                    let (path, dyn_, err) = s.in_.resolve_unqualified(col);
                    if let Some(path) = path {
                        return (Some(prepend("in", path)), dyn_, None);
                    }
                    (None, false, err)
                }
                RelScope::Static(s) => {
                    if s.bad {
                        return (None, false, None);
                    }
                    if s.has(col) {
                        return (Some(vec![col.to_string()]), false, None);
                    }
                    (None, false, None)
                }
                RelScope::Subquery(s) => {
                    let (path, dyn_, err) = s.inner.resolve_unqualified(col);
                    if err.is_some() {
                        return (None, dyn_, err);
                    }
                    if path.is_some() {
                        return (path, dyn_, None);
                    }
                    let (path, dyn_, err) = s.outer.resolve_unqualified(col);
                    if err.is_some() {
                        return (None, dyn_, err);
                    }
                    if path.is_some() {
                        return (
                            None,
                            dyn_,
                            Some("correlated subqueries not currently supported".into()),
                        );
                    }
                    (None, false, None)
                }
            }
        })
    }

    /// [`RelScope::resolve_unqualified`] for one side of a join, where a
    /// name that may or may not be a column of the table is an error.
    fn resolve_in_join(&self, col: &str) -> (Option<Path>, bool, Option<ScopeError>) {
        let (path, dyn_, err) = self.resolve_unqualified(col);
        if dyn_ && err.is_none() {
            let why = self.dynamic_why().unwrap_or_default();
            return (None, true, Some(ScopeError::Untyped { why, join: true }));
        }
        (path, dyn_, err)
    }

    /// Why the columns of the table `table` aren't known, if they aren't.
    pub fn table_why(&self, table: &str) -> Option<Rc<Why>> {
        super::grow(|| match self {
            RelScope::Dynamic(d) => (d.table == table).then(|| d.why.clone()),
            RelScope::Join(j) => j.left.table_why(table).or_else(|| j.right.table_why(table)),
            RelScope::JoinUsing(j) => {
                (j.join.left.table_why(table)).or_else(|| j.join.right.table_why(table))
            }
            RelScope::Select(s) => s.borrow().in_.table_why(table),
            RelScope::Static(_) => None,
            RelScope::Subquery(s) => s.inner.table_why(table),
        })
    }

    /// Why the columns of the table that an unqualified name resolves to
    /// aren't known.
    fn dynamic_why(&self) -> Option<Rc<Why>> {
        super::grow(|| match self {
            RelScope::Dynamic(d) => Some(d.why.clone()),
            RelScope::Join(j) => j.left.dynamic_why().or_else(|| j.right.dynamic_why()),
            RelScope::JoinUsing(j) => j
                .join
                .left
                .dynamic_why()
                .or_else(|| j.join.right.dynamic_why()),
            RelScope::Select(s) => s.borrow().in_.dynamic_why(),
            RelScope::Static(_) => None,
            RelScope::Subquery(s) => s.inner.dynamic_why().or_else(|| s.outer.dynamic_why()),
        })
    }

    pub fn star(
        &self,
        n: Node,
        table: &str,
        path: &[String],
    ) -> Result<Vec<sem::ThisExpr>, ScopeError> {
        super::grow(|| match self {
            RelScope::Dynamic(d) => Err(d.untyped()),
            RelScope::Join(j) => j.star(n, table, path),
            RelScope::JoinUsing(j) => {
                if !table.is_empty() {
                    // If this is a table.* match, then we don't need to worry about putting
                    // the USING columns on the left.  Just let the underlying join do the work.
                    return j.join.star(n, table, path);
                }
                // ANSI SQL says the USING columns are leftmost in the table, then the remaining.
                let mut out = Vec::new();
                for col in &j.columns {
                    let (left, _, err) = j.join.left.resolve_unqualified(col);
                    if let Some(err) = err {
                        return Err(err);
                    }
                    let mut p = with(path, "left");
                    p.extend(left.unwrap_or_default());
                    out.push(this_expr(n, sem::new_chain_nullish(&p)));
                }
                let out = j.filter_append(out, &j.join.left, n, &with(path, "left"))?;
                j.filter_append(out, &j.join.right, n, &with(path, "right"))
            }
            RelScope::Select(s) => s.borrow().in_.star(n, table, &with(path, "in")),
            RelScope::Static(s) => {
                if s.bad {
                    return Ok(Vec::new());
                }
                let mut out = Vec::new();
                if table.is_empty() || s.table == table {
                    for col in s.fields() {
                        let mut chain = sem::new_chain_nullish(path);
                        sem::chain_append_nullish(&mut chain, &col.name);
                        out.push(this_expr(n, chain));
                    }
                }
                Ok(out)
            }
            RelScope::Subquery(s) => s.inner.star(n, table, path),
        })
    }

    pub fn this(&self, n: Node, path: Path) -> sem::Expr {
        super::grow(|| match self {
            RelScope::Dynamic(_) => sem::new_this(n, sem::new_chain(&path)),
            RelScope::Join(j) => j.this(n, path),
            RelScope::JoinUsing(j) => j.join.this(n, path),
            RelScope::Select(s) => {
                let s = s.borrow();
                if s.grouped {
                    // The output table may not be set yet (as for HAVING), and
                    // a static table's this() doesn't look at it.
                    return sem::new_this(n, sem::new_chain(&with(&path, "out")));
                }
                s.in_.this(n, with(&path, "in"))
            }
            RelScope::Static(_) => sem::new_this(n, sem::new_chain(&path)),
            RelScope::Subquery(s) => s.inner.this(n, with(&path, "inner")),
        })
    }

    pub fn resolve_table(
        &self,
        n: Node,
        table: &str,
        path: Path,
    ) -> (Option<sem::Expr>, bool, Option<ScopeError>) {
        super::grow(|| match self {
            RelScope::Dynamic(d) => {
                if d.table == table {
                    // Can't refer to dynamic inputs by the table name because if the
                    // table changes to static and has a column of that name, the query
                    // semantics change.
                    return (None, true, Some(d.untyped()));
                }
                (None, false, None)
            }
            RelScope::Join(j) => j.resolve_table(n, table, path),
            RelScope::JoinUsing(j) => j.join.resolve_table(n, table, path),
            RelScope::Select(s) => s.borrow().in_.resolve_table(n, table, with(&path, "in")),
            RelScope::Static(s) => {
                if s.table == table {
                    return (Some(sem::new_this(n, sem::new_chain(&path))), false, None);
                }
                (None, false, None)
            }
            // XXX should search outer once we have suppport for correlated subq
            RelScope::Subquery(s) => s.inner.resolve_table(n, table, path),
        })
    }

    pub fn super_type(&self, sctx: &Context, unknown: &Type) -> Type {
        super::grow(|| match self {
            RelScope::Dynamic(_) => unknown.clone(),
            RelScope::Join(j) => j.super_type(sctx, unknown),
            RelScope::JoinUsing(j) => j.join.super_type(sctx, unknown),
            RelScope::Select(s) => {
                let s = s.borrow();
                let mut fields = vec![Field::new("in", s.in_.super_type(sctx, unknown))];
                if s.is_grouped() {
                    fields.push(Field::new("g", s.g_type(sctx)));
                }
                if let Some(out) = &s.out {
                    fields.push(Field::new(
                        "out",
                        RelScope::Static(out.clone()).super_type(sctx, unknown),
                    ));
                }
                sctx.must_lookup_type_record(fields)
            }
            RelScope::Static(s) => match &s.typ {
                None => unknown.clone(),
                Some(t) => t.clone(),
            },
            // We are currently treating a subquery like the select body and
            // not wrapping inner/outer paths etc. so for proper type checking
            // we just use the inner type for now without any prefix.
            RelScope::Subquery(s) => s.inner.super_type(sctx, unknown),
        })
    }

    /// Go's `tableScope.endScope`.
    pub fn end_scope(&self, n: Node, seq: sem::Seq) -> (sem::Seq, Rc<StaticTable>) {
        match self {
            RelScope::Select(s) => {
                let out = s.borrow().out.clone();
                match out {
                    None => (seq, bad_table()),
                    Some(out) => (
                        super::sql::values_expr(sem::new_this(n, sem::new_chain(&["out"])), seq),
                        out,
                    ),
                }
            }
            RelScope::Static(s) => (seq, s.clone()),
            // Only select scopes and static tables are table scopes.
            _ => panic!("end_scope on a non-table scope"),
        }
    }
}

fn this_expr(n: Node, chain: superdb_dag::Chain) -> sem::ThisExpr {
    sem::ThisExpr { node: n, chain }
}

impl JoinScope {
    fn resolve_qualified(&self, table: &str, col: &str) -> (Option<Path>, Option<ScopeError>) {
        let (left, err) = self.left.resolve_qualified(table, col);
        if err.is_some() {
            return (None, err);
        }
        if let Some(left) = left {
            let (chk, err) = self.right.resolve_qualified(table, col);
            if err.is_some() {
                return (None, err);
            }
            if chk.is_some() {
                return (
                    None,
                    Some(
                        format!(
                            "ambiguous qualified reference {}.{}",
                            quote(table),
                            quote(col)
                        )
                        .into(),
                    ),
                );
            }
            return (Some(prepend("left", left)), None);
        }
        let (right, err) = self.right.resolve_qualified(table, col);
        if err.is_some() {
            return (None, err);
        }
        if let Some(right) = right {
            return (Some(prepend("right", right)), None);
        }
        (None, None)
    }

    fn resolve_unqualified(&self, col: &str) -> (Option<Path>, bool, Option<ScopeError>) {
        let (left, ldyn, err) = self.left.resolve_in_join(col);
        if err.is_some() {
            return (None, ldyn, err);
        }
        if let Some(left) = left {
            let (chk, rdyn, err) = self.right.resolve_in_join(col);
            if err.is_some() {
                return (None, rdyn, err);
            }
            if chk.is_some() {
                return (
                    None,
                    false,
                    Some(format!("ambiguous unqualified column {}", quote(col)).into()),
                );
            }
            return (Some(prepend("left", left)), false, None);
        }
        let (right, rdyn, err) = self.right.resolve_in_join(col);
        if err.is_some() {
            return (None, rdyn, err);
        }
        if let Some(right) = right {
            return (Some(prepend("right", right)), rdyn, None);
        }
        (None, false, None)
    }

    fn star(
        &self,
        n: Node,
        table: &str,
        path: &[String],
    ) -> Result<Vec<sem::ThisExpr>, ScopeError> {
        let has = |rs: &RelScope| {
            let (e, _, err) = rs.resolve_table(n, table, Vec::new());
            e.is_some() || err.is_some()
        };
        let star = |rs: &RelScope, other: &RelScope, side| {
            if !table.is_empty() && !has(rs) && has(other) {
                return Ok(Vec::new());
            }
            rs.star(n, table, &with(path, side))
                .map_err(ScopeError::in_join)
        };
        let mut left = star(&self.left, &self.right, "left")?;
        let right = star(&self.right, &self.left, "right")?;
        left.extend(right);
        Ok(left)
    }

    fn this(&self, n: Node, path: Path) -> sem::Expr {
        let left = self.left.this(n, with(&path, "left"));
        let right = self.right.this(n, with(&path, "right"));
        sem::Expr::Record(join_spread(n, Some(left), Some(right)))
    }

    fn resolve_table(
        &self,
        n: Node,
        name: &str,
        path: Path,
    ) -> (Option<sem::Expr>, bool, Option<ScopeError>) {
        let (e, dyn_, err) = self.left.resolve_table(n, name, with(&path, "left"));
        if err.is_some() {
            return (None, dyn_, err);
        }
        if let Some(e) = e {
            let (ambig, _, _) = self.right.resolve_table(n, name, with(&path, "right"));
            if ambig.is_some() {
                return (
                    None,
                    dyn_,
                    Some(format!("ambiguous table reference {}", quote(name)).into()),
                );
            }
            return (Some(e), dyn_, None);
        }
        self.right.resolve_table(n, name, with(&path, "right"))
    }

    fn super_type(&self, sctx: &Context, unknown: &Type) -> Type {
        sctx.must_lookup_type_record(vec![
            Field::new("left", self.left.super_type(sctx, unknown)),
            Field::new("right", self.right.super_type(sctx, unknown)),
        ])
    }
}

impl JoinUsingScope {
    pub fn new(join: Rc<JoinScope>, columns: Vec<String>) -> JoinUsingScope {
        JoinUsingScope { join, columns }
    }

    fn filter_append(
        &self,
        mut out: Vec<sem::ThisExpr>,
        rs: &RelScope,
        n: Node,
        path: &[String],
    ) -> Result<Vec<sem::ThisExpr>, ScopeError> {
        let exprs = rs.star(n, "", path).map_err(ScopeError::in_join)?;
        for this in exprs {
            let last = &this.chain[this.chain.len() - 1].id;
            if !self.columns.iter().any(|c| c == last) {
                out.push(this);
            }
        }
        Ok(out)
    }
}

/// spread left/right join legs into "this"
pub fn join_spread(n: Node, left: Option<sem::Expr>, right: Option<sem::Expr>) -> sem::RecordExpr {
    let left = left.unwrap_or_else(|| sem::new_this(n, Vec::new()));
    let right = right.unwrap_or_else(|| sem::new_this(n, Vec::new()));
    sem::RecordExpr {
        node: n,
        elems: vec![
            sem::RecordElem::Spread(sem::SpreadElem {
                node: n,
                expr: left,
            }),
            sem::RecordElem::Spread(sem::SpreadElem {
                node: n,
                expr: right,
            }),
        ],
    }
}

impl Translator {
    /// The table that `seq` produces, whose rows are of type `typ`.
    pub fn new_table_from_type(&mut self, typ: Option<&Type>, seq: &sem::Seq) -> RelScope {
        if let Some(typ) = typ {
            if is_bad_type(typ) {
                return bad_rel();
            }
            if let Some(rec) = self.record_of(typ) {
                return RelScope::Static(Rc::new(StaticTable {
                    typ: Some(rec),
                    ..StaticTable::default()
                }));
            }
        }
        RelScope::Dynamic(Rc::new(DynamicTable {
            why: Rc::new(self.why_untyped(typ, seq)),
            ..DynamicTable::default()
        }))
    }

    pub fn record_of(&mut self, typ: &Type) -> Option<Type> {
        let u = typ.under().clone();
        match &u {
            Type::Record(_) => Some(u),
            Type::Union(un) => {
                if super::checker::has_unknown(&u) {
                    return None;
                }
                // A fused type has at most one unnamed record type in a union, but
                // the fuser keeps named types apart, so a union like foo|{b:int64}
                // can have more than one record type.  Fuse them so the table has
                // the columns of all of them.
                let mut recs = Vec::new();
                for t in un.iter() {
                    if let Some(r) = self.record_of(t) {
                        recs.push(r);
                    }
                }
                if !recs.is_empty() {
                    let fused = self.ck_fuse(&recs);
                    if let Type::Record(_) = fused.under() {
                        return Some(fused.under().clone());
                    }
                }
                None
            }
            Type::Super(w) => {
                let inner = w.wrapped().clone();
                self.record_of(&inner)
            }
            _ => None,
        }
    }
}

/// Go's `addTableAlias`.
pub fn add_table_alias(t: &RelScope, table: &str) -> RelScope {
    match t {
        RelScope::Dynamic(d) => RelScope::Dynamic(Rc::new(DynamicTable {
            table: table.to_string(),
            ..(**d).clone()
        })),
        RelScope::Static(s) => RelScope::Static(Rc::new(StaticTable {
            table: table.to_string(),
            ..(**s).clone()
        })),
        // There shouldn't be any other table types.
        _ => panic!("add_table_alias on a non-table"),
    }
}
