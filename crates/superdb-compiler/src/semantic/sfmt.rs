//! Formatting AST expressions as text, for the names of derived columns.
//!
//! Go: `compiler/sfmt` (`ASTExpr` and `canon`, with the `formatter` it
//! writes through).  Go's formatter writes a subquery's body on lines of
//! its own, indented, so a column name derived from `select (select 1)` is
//! "(  select 1\n)".  [`ast_expr_one_line`], which names derived columns,
//! writes it on one line instead, "(select 1)" (see port/DIVERGENCES.md).

use crate::ast;

/// Go's `sfmt.AST`: a parsed query as query text (`super compile -C`).
pub fn ast(seq: &ast::Seq) -> String {
    if seq.is_empty() {
        return String::new();
    }
    let mut c = Canon::new(false);
    if let [ast::Op::Script(script)] = seq.as_slice() {
        c.script(script);
        c.flush();
        return c.s;
    }
    c.query(seq);
    c.flush();
    c.s
}

/// Go's `sfmt.ASTExpr`.
pub fn ast_expr(e: &ast::Expr) -> String {
    let mut c = Canon::new(false);
    c.call_form = true;
    c.expr(Some(e));
    c.flush();
    c.s
}

/// Go's `sfmt.ASTExpr`, but on one line: where Go starts a new line or
/// indents, this writes a single space, except after an opening bracket
/// or a space and before a closing bracket.  So a subquery's body reads as
/// it would be typed: `(select 1)`, `[values 1]`, `exists (select 1)`.
pub fn ast_expr_one_line(e: &ast::Expr) -> String {
    let mut c = Canon::new(true);
    c.call_form = true;
    c.expr(Some(e));
    c.flush();
    c.s
}

/// Go's `canon` and the `formatter` it embeds.
struct Canon {
    s: String,
    indent: i64,
    tab: i64,
    need_tab: bool,
    need_ret: bool,
    head: bool,
    first: bool,
    /// Writing on one line (see [`ast_expr_one_line`]).
    one_line: bool,
    /// Writing a method call, `a.f(b)`, as a function call, `f(a, b)`, as
    /// the names of derived columns do.
    call_form: bool,
    /// On one line, a space is due before the next text.
    pending_space: bool,
}

pub(crate) fn quoted_name(name: &str) -> String {
    if superdb::sup::is_identifier(name) {
        name.to_string()
    } else {
        superdb::sup::quoted_string(name)
    }
}

/// Go's `%q`.
pub(crate) fn go_quote(s: &str) -> String {
    super::scope::quote(s)
}

impl Canon {
    fn new(one_line: bool) -> Canon {
        Canon {
            s: String::new(),
            indent: 0,
            tab: 2,
            need_tab: false,
            need_ret: false,
            head: true,
            first: true,
            one_line,
            call_form: false,
            pending_space: false,
        }
    }

    /// Appends text, on one line with the space that's due, if any.
    fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.pending_space {
            self.pending_space = false;
            let after_open = matches!(self.s.chars().last(), None | Some('(' | '[' | ' '));
            if !after_open && !text.starts_with([')', ']', ' ']) {
                self.s.push(' ');
            }
        }
        self.s.push_str(text);
    }

    /// Appends a line break, or on one line makes a space due.
    fn push_newline(&mut self) {
        if self.one_line {
            self.pending_space = true;
        } else {
            self.s.push('\n');
        }
    }

    fn flush(&mut self) {
        if self.need_ret {
            self.push_newline();
            self.need_ret = false;
        }
    }

    fn write_tab(&mut self) {
        self.flush();
        if self.one_line {
            if self.indent > 0 {
                self.pending_space = true;
            }
        } else {
            for _ in 0..self.indent.max(0) {
                self.s.push(' ');
            }
        }
        self.need_tab = false;
    }

    fn write(&mut self, s: &str) {
        self.flush();
        if self.need_tab {
            self.write_tab();
        }
        self.push(s);
    }

    fn open(&mut self, s: &str) {
        if !s.is_empty() {
            self.write(s);
        }
        self.indent += self.tab;
    }

    fn close(&mut self) {
        self.indent -= self.tab;
    }

    fn ret(&mut self) {
        self.need_tab = true;
        self.need_ret = true;
    }

    fn space(&mut self) {
        self.write(" ");
    }

    fn assignment(&mut self, lhs: Option<&ast::Expr>, rhs: &ast::Expr) {
        if let Some(lhs) = lhs {
            self.expr(Some(lhs));
            self.write(":=");
        }
        self.expr(Some(rhs));
    }

    fn assignments(&mut self, assignments: &[ast::Assignment]) {
        for (k, a) in assignments.iter().enumerate() {
            if k > 0 {
                self.write(",");
            }
            self.assignment(a.lhs.as_ref(), &a.rhs);
        }
    }

    fn exprs(&mut self, exprs: &[ast::Expr]) {
        for (k, e) in exprs.iter().enumerate() {
            if k > 0 {
                self.write(", ");
            }
            self.expr(Some(e));
        }
    }

    /// Writes `e`, in parentheses if it binds more loosely than `max`.
    fn operand(&mut self, e: &ast::Expr, max: Level) {
        let parens = expr_level(e) > max;
        self.maybe_write("(", parens);
        self.expr(Some(e));
        self.maybe_write(")", parens);
    }

    fn expr(&mut self, e: Option<&ast::Expr>) {
        super::grow(|| self.expr_inner(e))
    }

    fn expr_inner(&mut self, e: Option<&ast::Expr>) {
        use ast::Expr as E;
        let Some(e) = e else {
            self.write("null");
            return;
        };
        match e {
            E::AggFuncExpr(e) => {
                let distinct = if e.distinct { "distinct " } else { "" };
                self.write(&format!("{}({distinct}", e.name));
                if let Some(x) = &e.expr {
                    self.expr(Some(x));
                }
                for p in &e.params {
                    self.write(", ");
                    self.expr(Some(p));
                }
                self.write(")");
                if let Some(f) = &e.filter {
                    self.write(" filter ");
                    self.expr(Some(f));
                }
            }
            E::SQLAsExpr(e) => {
                self.expr(Some(&e.expr));
                if let Some(label) = &e.label {
                    self.write(&format!(" as {}", label.name));
                }
            }
            E::Primitive(e) => self.literal(e),
            E::IDExpr(e) => self.write(&e.id.name),
            E::DoubleQuoteExpr(e) => {
                let q = go_quote(&e.text);
                self.write(&q);
            }
            E::UnaryExpr(e) => {
                self.write(&e.op);
                let start = self.s.len();
                self.operand(&e.operand, Level::Unary);
                if e.op == "-" {
                    let literal = matches!(e.operand, E::Primitive(_));
                    separate_minus(&mut self.s, start, !literal);
                }
            }
            E::BinaryExpr(e) => self.binary(e),
            E::CondExpr(e) => {
                self.write("(");
                self.expr(Some(&e.cond));
                self.write(") ? ");
                self.expr(Some(&e.then));
                self.write(" : ");
                self.expr(Some(&e.else_));
            }
            E::CallExpr(e) => {
                let mut args = &e.args[..];
                // A method call on an identifier may call a package's function
                // (e.g., geo.f(x)), which the function-call form would change.
                if !self.call_form
                    && let Some(id) = package_of_call(e)
                {
                    self.write(&format!("{}.", quoted_id(&id.name)));
                    args = &args[1..];
                }
                self.func_ref_as_call(&e.func);
                self.write("(");
                self.exprs(args);
                self.write(")");
            }
            E::CaseExpr(e) => {
                self.write("case");
                if let Some(x) = &e.expr {
                    self.write(" ");
                    self.expr(Some(x));
                }
                for when in &e.whens {
                    self.write(" when ");
                    self.expr(Some(&when.cond));
                    self.write(" then ");
                    self.expr(Some(&when.then));
                }
                if let Some(x) = &e.else_ {
                    self.write(" else ");
                    self.expr(Some(x));
                }
                self.write(" end");
            }
            E::ExtractExpr(e) => {
                self.write("EXTRACT(");
                self.expr(Some(&e.part));
                self.write(" FROM ");
                self.expr(Some(&e.expr));
                self.write(")");
            }
            E::TypeValue(e) => {
                self.write("<");
                self.typ(&e.value);
                self.write(">");
            }
            E::RegexpExpr(e) => {
                self.write(&format!("/{}/", e.pattern));
            }
            E::GlobExpr(e) => self.write(&e.pattern),
            E::IndexExpr(e) => {
                self.operand(&e.expr, Level::Postfix);
                self.write("[");
                self.expr(Some(&e.index));
                self.write("]");
            }
            E::MatchExpr(e) => {
                self.write("match ");
                self.assignment(e.name.as_ref(), &e.expr);
                if !e.with.is_empty() {
                    self.write(" with ");
                    self.assignments(&e.with);
                }
                for mc in &e.cases {
                    self.write(" when ");
                    self.typ(&mc.typ);
                    self.write(" then ");
                    self.expr(Some(&mc.expr));
                }
                if let Some(x) = &e.else_ {
                    self.write(" else ");
                    self.expr(Some(x));
                }
                self.write(" end");
            }
            E::TypeAssertExpr(e) => {
                self.operand(&e.expr, Level::Postfix);
                if let ast::Type::TypeUnion(_) = &e.typ {
                    // A union type is formatted in parentheses.
                    self.write(".");
                    self.typ(&e.typ);
                } else {
                    self.write(".(");
                    self.typ(&e.typ);
                    self.write(")");
                }
            }
            E::IsNullExpr(e) => {
                self.operand(&e.expr, Level::Add);
                self.write(" IS ");
                if e.not {
                    self.write("NOT ");
                }
                self.write("NULL");
            }
            E::SliceExpr(e) => {
                self.operand(&e.expr, Level::Postfix);
                self.write("[");
                if let Some(x) = &e.from {
                    self.operand(x, Level::Add);
                }
                self.write(":");
                if let Some(x) = &e.to {
                    self.operand(x, Level::Add);
                }
                self.write("]");
            }
            E::SearchTermExpr(e) => self.write(&e.text),
            E::StarExpr(e) => {
                if !e.table.is_empty() {
                    let q = quoted_name(&e.table);
                    self.write(&q);
                    self.write(".");
                }
                self.write("*");
            }
            E::RecordExpr(e) => {
                self.write("{");
                for (k, elem) in e.elems.iter().enumerate() {
                    if k != 0 {
                        self.write(",");
                    }
                    match elem {
                        ast::RecordElem::FieldElem(f) => {
                            let q = quoted_name(&f.name.text);
                            self.write(&q);
                            if f.opt {
                                self.write("?");
                            }
                            self.write(":");
                            self.expr(Some(&f.value));
                        }
                        ast::RecordElem::ExprElem(x) => self.expr(Some(&x.expr)),
                        ast::RecordElem::SpreadElem(x) => {
                            self.write("...");
                            self.expr(Some(&x.expr));
                        }
                    }
                }
                self.write("}");
            }
            E::CastExpr(e) => {
                self.write("CAST(");
                self.expr(Some(&e.expr));
                self.write(" AS ");
                self.typ(&e.typ);
                self.write(")");
            }
            E::SubstringExpr(e) => {
                self.write("SUBSTRING(");
                self.expr(Some(&e.expr));
                if let Some(x) = &e.from {
                    self.write(" FROM ");
                    self.expr(Some(x));
                }
                if let Some(x) = &e.for_ {
                    self.write(" FOR ");
                    self.expr(Some(x));
                }
                self.write(")");
            }
            E::ArrayExpr(e) => {
                self.write("[");
                self.array_elems(&e.elems);
                self.write("]");
            }
            E::SetExpr(e) => {
                self.write("set[");
                self.array_elems(&e.elems);
                self.write("]");
            }
            E::MapExpr(e) => {
                self.write("map{");
                for (k, entry) in e.entries.iter().enumerate() {
                    if k != 0 {
                        self.write(",");
                    }
                    self.expr(Some(&entry.key));
                    self.write(":");
                    self.expr(Some(&entry.value));
                }
                self.write("}");
            }
            E::SubqueryExpr(e) => {
                let (open, close) = if e.array { ("[", "]") } else { ("(", ")") };
                if e.materialized {
                    self.write("materialized ");
                }
                self.open(open);
                self.head = true;
                self.seq(&e.body);
                self.close();
                self.ret();
                self.flush();
                self.write(close);
            }
            E::ExistsExpr(e) => {
                // On one line, exists is spaced as it's typed.
                self.open(if self.one_line { "exists (" } else { "exists(" });
                self.head = true;
                self.seq(&e.body);
                self.close();
                self.ret();
                self.flush();
                self.write(")");
            }
            E::FStringExpr(e) => self.fstring(e),
            E::BetweenExpr(e) => {
                self.write("(");
                self.operand(&e.expr, Level::Compare);
                if e.not {
                    self.write(" not");
                }
                self.write(" between ");
                self.operand(&e.lower, Level::Compare);
                self.write(" and ");
                self.operand(&e.upper, Level::Compare);
                self.write(")");
            }
            E::SQLTimeExpr(e) => {
                self.write(&format!(
                    "{} {}",
                    e.typ.to_uppercase(),
                    superdb::sup::quoted_string(&e.value.text)
                ));
            }
            E::TupleExpr(e) => {
                self.write("(");
                self.exprs(&e.elems);
                self.write(")");
            }
            E::FuncNameExpr(f) => {
                self.write("&");
                self.write(&qualified_func_name(f));
            }
            E::LambdaExpr(_) => self.write("(unknown expr *ast.LambdaExpr)"),
        }
    }

    fn fstring(&mut self, e: &ast::FStringExpr) {
        self.write("f\"");
        for elem in &e.elems {
            match elem {
                ast::FStringElem::FStringExprElem(x) => {
                    self.write("{");
                    self.expr(Some(&x.expr));
                    self.write("}");
                }
                ast::FStringElem::FStringTextElem(x) => self.write(&x.text),
            }
        }
        self.write("\"");
    }

    fn lambda(&mut self, lambda: &ast::LambdaExpr) {
        self.write("(lambda ");
        self.ids(&lambda.params);
        self.write(":");
        self.expr(Some(&lambda.expr));
        self.write(")");
    }

    fn ids(&mut self, ids: &[ast::ID]) {
        for (k, id) in ids.iter().enumerate() {
            if k > 0 {
                self.write(", ");
            }
            self.write(&id.name);
        }
    }

    /// Go writes a newline here; on one line, a space is due instead.
    fn next(&mut self) {
        if self.first {
            self.first = false;
        } else if self.one_line {
            self.flush();
            if self.need_tab {
                self.write_tab();
            }
            self.pending_space = true;
        } else {
            self.write("\n");
        }
        self.need_ret = false;
        self.write_tab();
        if self.head {
            self.head = false;
        } else {
            self.write("| ");
        }
    }

    fn decl(&mut self, d: &ast::Decl) {
        use ast::Decl as D;
        match d {
            D::ConstDecl(d) => {
                self.write(&format!("const {} = ", d.name.name));
                self.expr(Some(&d.expr));
            }
            D::FuncDecl(d) => {
                self.write(&format!("fn {}(", d.name.name));
                self.ids(&d.lambda.params);
                self.open("): (");
                self.ret();
                self.expr(Some(&d.lambda.expr));
                self.close();
                self.ret();
                self.flush();
                self.write(")");
            }
            D::OpDecl(d) => {
                self.write(&format!("op {} ", d.name.name));
                self.ids(&d.params);
                self.write(": ");
                self.decl_body(&d.body);
            }
            D::QueryDecl(d) => {
                self.write(&format!("let {} = ", quoted_name(&d.name.name)));
                if d.materialized {
                    self.write("materialized ");
                }
                self.decl_body(&d.body);
            }
            D::TypeDecl(d) => {
                self.write(&format!("type {} = ", quoted_name(&d.name.name)));
                self.typ(&d.typ);
            }
            D::TypeQueryDecl(d) => {
                self.write(&format!("type {} = ", quoted_name(&d.name.name)));
                self.decl_body(&d.body);
            }
            D::ImportDecl(d) => {
                if d.path.is_empty() {
                    self.write(&format!("import {}", quoted_id(&d.name)));
                    if !d.version.is_empty() {
                        self.write(&format!("@{}", d.version));
                    }
                } else {
                    self.write(&format!("import {}", superdb::sup::quoted_string(&d.path)));
                }
                if let Some(alias) = &d.alias {
                    self.write(&format!(" as {}", quoted_id(&alias.name)));
                }
            }
            D::PragmaDecl(_) => {
                self.open("unknown decl: *ast.PragmaDecl");
                self.close();
            }
        }
    }

    fn decl_body(&mut self, body: &ast::Seq) {
        self.open("(");
        self.ret();
        self.flush();
        self.head = true;
        self.seq(body);
        self.close();
        self.ret();
        self.flush();
        self.write(")");
        self.head = true;
        self.first = true;
    }

    /// A pipe body, between brackets on lines of their own (Go's pattern
    /// for fork, switch and unnest's into).
    fn path(&mut self, seq: &ast::Seq) {
        self.open("");
        self.head = true;
        self.seq(seq);
        self.close();
        self.ret();
    }

    fn seq(&mut self, seq: &ast::Seq) {
        for o in seq {
            self.op(o);
        }
    }

    fn op(&mut self, o: &ast::Op) {
        super::grow(|| self.op_inner(o))
    }

    fn op_inner(&mut self, o: &ast::Op) {
        use ast::Op as O;
        match o {
            O::ScopeOp(o) => self.scope(o, true),
            O::ForkOp(o) => {
                self.next();
                self.open("fork");
                for p in &o.paths {
                    self.ret();
                    self.write("(");
                    self.path(p);
                    self.write(")");
                }
                self.close();
                self.flush();
            }
            O::SwitchOp(o) => {
                self.next();
                self.write("switch");
                if let Some(e) = &o.expr {
                    self.write(" ");
                    self.expr(Some(e));
                }
                for k in &o.cases {
                    self.ret();
                    if let Some(e) = &k.expr {
                        self.write("case ");
                        self.expr(Some(e));
                    } else {
                        self.write("default");
                    }
                    self.write(" (");
                    self.path(&k.path);
                    self.write(")");
                }
                // Go closes here without an open, so the indent can go
                // negative, which indents nothing.
                self.close();
                self.flush();
            }
            O::FromOp(o) => {
                self.next();
                self.write("from ");
                self.fmt_from_item(&o.item);
            }
            O::AggregateOp(o) => {
                self.next();
                self.aggregate(&o.aggs, &o.keys, o.limit);
            }
            O::CallOp(o) => {
                self.next();
                match &o.package {
                    Some(package) => self.write(&format!(
                        "call {}.{} ",
                        quoted_id(&package.name),
                        quoted_id(&o.name.name)
                    )),
                    None => self.write(&format!("call {} ", quoted_name(&o.name.name))),
                }
                self.func_or_exprs(&o.args);
            }
            O::CountOp(o) => {
                // Go formats a bare count by dereferencing its nil
                // record (see port/DIVERGENCES.md).
                self.next();
                self.write("count");
                if let Some(e) = &o.expr {
                    self.write(" ");
                    self.record(e);
                }
            }
            O::CutOp(o) => {
                self.next();
                self.write("cut ");
                self.assignments(&o.args);
            }
            O::DistinctOp(o) => {
                self.next();
                self.write("distinct ");
                self.expr(Some(&o.expr));
            }
            O::DropOp(o) => {
                self.next();
                self.write("drop ");
                self.exprs(&o.args);
            }
            O::SortOp(o) => {
                self.next();
                self.write("sort");
                if o.reverse {
                    self.write(" -r");
                }
                self.sort_exprs(&o.exprs);
            }
            O::LoadOp(o) => {
                self.next();
                let q = superdb::sup::quoted_string(&o.table.text);
                self.write(&format!("load {q}"));
                self.op_args(&o.args);
            }
            O::HeadOp(o) => {
                self.next();
                self.open("head");
                if let Some(e) = &o.count {
                    self.write(" ");
                    self.expr(Some(e));
                }
                self.close();
            }
            O::TailOp(o) => {
                self.next();
                self.open("tail");
                if let Some(e) = &o.count {
                    self.write(" ");
                    self.expr(Some(e));
                }
                self.close();
            }
            O::UniqOp(o) => {
                self.next();
                self.write("uniq");
                if o.cflag {
                    self.write(" -c");
                }
            }
            O::PassOp(_) => {
                self.next();
                self.write("pass");
            }
            O::ExprOp(o) => {
                let e = &o.expr;
                if is_agg_func(e) {
                    self.next();
                    let agg = [ast::Assignment {
                        lhs: None,
                        rhs: e.clone(),
                        loc: o.loc,
                    }];
                    self.aggregate(&agg, &[], 0);
                    return;
                }
                self.next();
                let which = if is_search(e) {
                    "search "
                } else if is_bool(e) {
                    "where "
                } else if !matches!(e, ast::Expr::CallExpr(_)) {
                    "values "
                } else {
                    ""
                };
                if which.is_empty() {
                    self.expr(Some(e));
                } else {
                    self.open(which);
                    self.expr(Some(e));
                    self.close();
                }
            }
            O::SearchOp(o) => {
                self.next();
                self.open("search ");
                self.expr(Some(&o.expr));
                self.close();
            }
            O::WhereOp(o) => {
                self.next();
                self.open("where ");
                self.expr(Some(&o.expr));
                self.close();
            }
            O::TopOp(o) => {
                self.next();
                self.write("top");
                if o.reverse {
                    self.write(" -r");
                }
                if let Some(e) = &o.limit {
                    self.write(" ");
                    self.expr(Some(e));
                }
                self.sort_exprs(&o.exprs);
            }
            O::PutOp(o) => {
                self.next();
                self.write("put ");
                self.assignments(&o.args);
            }
            O::RenameOp(o) => {
                self.next();
                self.write("rename ");
                self.assignments(&o.args);
            }
            O::FuseOp(o) => {
                self.next();
                self.write(if o.complete { "superfuse" } else { "fuse" });
            }
            O::JoinOp(o) => {
                self.next();
                if !o.style.is_empty() {
                    self.write(&format!("{} ", o.style));
                }
                self.write("join");
                if !o.right_input.is_empty() {
                    self.open(" (");
                    self.head = true;
                    self.seq(&o.right_input);
                    self.close();
                    self.ret();
                    self.flush();
                    self.write(")");
                }
                if let Some(a) = &o.alias {
                    self.write(&format!(" as {{{},{}}}", a.left.name, a.right.name));
                }
                // Go panics on a join without a condition.
                if let Some(c) = &o.cond {
                    self.join_cond(c);
                }
            }
            O::AssignmentOp(o) => {
                self.next();
                let all_aggs = o.assignments.iter().all(|a| is_agg_func(&a.rhs));
                // Only the semantic pass can tell whether a call of a package's
                // function aggregates.
                let ambiguous = o.assignments.iter().any(|a| may_call_package(&a.rhs));
                self.open(if all_aggs {
                    "aggregate "
                } else if ambiguous {
                    ""
                } else {
                    "put "
                });
                self.assignments(&o.assignments);
                self.close();
            }
            O::MergeOp(o) => {
                self.next();
                self.write("merge");
                self.sort_exprs(&o.exprs);
            }
            O::UnnestOp(o) => {
                self.next();
                self.write("unnest ");
                self.assignment(o.name.as_ref(), &o.expr);
                if !o.with.is_empty() {
                    self.write(" with ");
                    self.assignments(&o.with);
                }
                if !o.body.is_empty() {
                    self.write(" into (");
                    self.path(&o.body);
                    self.flush();
                    self.write(")");
                }
            }
            O::ValuesOp(o) => {
                self.next();
                self.write("values ");
                self.exprs(&o.exprs);
            }
            O::SQLOp(o) => self.sql_query_body(&o.body),
            O::OutputOp(o) => {
                self.next();
                self.write(&format!("output {}", o.name.name));
            }
            O::DebugOp(o) => {
                self.next();
                self.write("debug");
                if let Some(e) = &o.expr {
                    self.write(" ");
                    self.expr(Some(e));
                }
                if let Some(f) = &o.filter {
                    self.write(" filter (");
                    self.expr(Some(f));
                    self.write(")");
                }
            }
            // Go has no case for these and panics (see port/DIVERGENCES.md).
            O::SkipOp(o) => {
                self.next();
                self.write("skip ");
                self.expr(Some(&o.count));
            }
            O::AssertOp(o) => {
                self.next();
                self.write("assert ");
                self.expr(Some(&o.expr));
            }
            O::InferOp(o) => {
                self.next();
                self.write("infer");
                if let Some(e) = &o.limit {
                    self.write(" ");
                    self.expr(Some(e));
                }
            }
            O::ShapesOp(o) => {
                self.next();
                self.write("shapes");
                if let Some(e) = &o.expr {
                    self.write(" ");
                    self.expr(Some(e));
                }
            }
            O::Delete(_) | O::FileScan(_) | O::Script(_) => {
                self.next();
                self.write("(unknown op)");
            }
        }
    }

    /// Go's aggregate case, which `ExprOp` reaches through `isAggFunc`.
    fn aggregate(&mut self, aggs: &[ast::Assignment], keys: &[ast::Assignment], limit: i64) {
        self.open("aggregate");
        self.ret();
        self.open("");
        self.assignments(aggs);
        if !keys.is_empty() {
            self.write(" by ");
            self.assignments(keys);
        }
        if limit != 0 {
            self.write(&format!(" -with limit {limit}"));
        }
        self.close();
        self.close();
    }

    fn record(&mut self, e: &ast::RecordExpr) {
        // The expression arm formats a record; this wraps it to get there.
        let e = ast::Expr::RecordExpr(std::sync::Arc::new(e.clone()));
        self.expr(Some(&e));
    }

    fn sql_query_body(&mut self, query: &ast::SQLQueryBody) {
        super::grow(|| self.sql_query_body_inner(query))
    }

    fn sql_query_body_inner(&mut self, query: &ast::SQLQueryBody) {
        use ast::SQLQueryBody as Q;
        match query {
            Q::SQLQuery(query) => {
                if let Some(with) = &query.with {
                    self.next();
                    self.write("with ");
                    if with.recursive {
                        self.write("recursive ");
                    }
                    for (i, cte) in with.ctes.iter().enumerate() {
                        if i > 0 {
                            self.write(", ");
                        }
                        self.write(&format!("{} as ", cte.name.name));
                        if cte.materialized {
                            self.write("materialized ");
                        }
                        self.open("(");
                        self.sql_query_body(&cte.body);
                        self.close();
                        self.ret();
                        self.write(")");
                    }
                }
                self.head = true;
                self.sql_query_body(&query.body);
                if let Some(order_by) = &query.order_by {
                    self.ret();
                    self.write("order by");
                    self.sort_exprs(&order_by.exprs);
                }
                if let Some(limoff) = &query.limit {
                    self.ret();
                    self.write("limit ");
                    self.expr(limoff.limit.as_ref());
                    if let Some(offset) = &limoff.offset {
                        self.ret();
                        self.write("offset ");
                        self.expr(Some(offset));
                    }
                }
            }
            Q::SQLSelect(query) => {
                self.next();
                self.write("select ");
                if query.distinct {
                    self.write("distinct ");
                }
                for (i, a) in query.selection.args.iter().enumerate() {
                    if i > 0 {
                        self.write(", ");
                    }
                    self.expr(Some(&a.expr));
                    if let Some(label) = &a.label {
                        self.write(&format!(" as {}", label.name));
                    }
                }
                if let Some(from) = &query.from {
                    self.head = true;
                    self.ret();
                    self.write("from ");
                    self.table_expr(from);
                }
                if let Some(e) = &query.where_ {
                    self.ret();
                    self.write("where ");
                    self.expr(Some(e));
                }
                if !query.group_by.is_empty() {
                    self.ret();
                    self.write("group by ");
                    self.exprs(&query.group_by);
                }
                if let Some(e) = &query.having {
                    self.ret();
                    self.write("having ");
                    self.expr(Some(e));
                }
            }
            Q::SQLUnion(query) => {
                self.sql_query_body(&query.left);
                self.ret();
                self.write("union");
                self.write(if query.distinct { " distinct" } else { " all" });
                self.head = true;
                self.sql_query_body(&query.right);
            }
            Q::SQLValues(query) => {
                self.next();
                self.write("values ");
                self.exprs(&query.exprs);
            }
        }
    }

    fn func_or_exprs(&mut self, args: &[ast::Expr]) {
        for (k, a) in args.iter().enumerate() {
            if k > 0 {
                self.write(", ");
            }
            match a {
                ast::Expr::LambdaExpr(l) => self.lambda(l),
                _ => self.expr(Some(a)),
            }
        }
    }

    fn fmt_from_item(&mut self, item: &ast::FromItem) {
        use ast::FromSource as S;
        match &item.source {
            S::FromEval(s) => self.fstring(&s.expr),
            S::GlobExpr(s) => self.write(&s.pattern),
            S::RegexpExpr(s) => self.write(&format!("/{}/", s.pattern)),
            S::Text(s) => self.write(&quoted_name(&s.text)),
            // Go has no case for this and panics.
            S::DBMeta(s) => self.write(&format!(":{}", s.meta.text)),
        }
        self.op_args(&item.args);
    }

    fn sql_from_item(&mut self, item: &ast::SQLFromItem) {
        match &item.input {
            ast::SQLTableInput::FromItem(input) => self.fmt_from_item(input),
            ast::SQLTableInput::SQLPipe(pipe) => {
                self.open("(");
                self.head = true;
                self.seq(&pipe.body);
                self.close();
                self.ret();
                self.write(")");
            }
        }
        if let Some(alias) = &item.alias {
            self.write(&format!(" as {}", quoted_name(&alias.name)));
            if !alias.columns.is_empty() {
                self.write(" (");
                let mut comma = "";
                for col in &alias.columns {
                    self.write(&format!("{comma}{}", quoted_name(&col.name)));
                    comma = ", ";
                }
                self.write(")");
            }
        }
    }

    fn table_expr(&mut self, e: &ast::SQLTableExpr) {
        super::grow(|| match e {
            ast::SQLTableExpr::SQLFromItem(e) => self.sql_from_item(e),
            ast::SQLTableExpr::SQLCrossJoin(e) => {
                self.table_expr(&e.left);
                self.ret();
                self.write("cross join ");
                self.table_expr(&e.right);
            }
            ast::SQLTableExpr::SQLJoin(e) => {
                self.table_expr(&e.left);
                self.ret();
                if !e.style.is_empty() {
                    self.write(&format!("{} ", e.style));
                }
                self.write("join ");
                self.table_expr(&e.right);
                self.join_cond(&e.cond);
            }
        })
    }

    fn join_cond(&mut self, e: &ast::JoinCond) {
        match e {
            ast::JoinCond::JoinOnCond(e) => {
                self.write(" on ");
                self.expr(Some(&e.expr));
            }
            ast::JoinCond::JoinUsingCond(e) => {
                self.write(" using (");
                self.ids(&e.fields);
                self.write(")");
            }
        }
    }

    fn scope(&mut self, s: &ast::ScopeOp, parens: bool) {
        if parens {
            self.open("(");
            self.ret();
        }
        for d in &s.decls {
            self.decl(d);
            self.ret();
        }
        self.flush();
        self.seq(&s.body);
        if parens {
            self.close();
            self.ret();
            self.flush();
            self.write(")");
        }
    }

    /// Go's `canon.query`.
    fn query(&mut self, seq: &ast::Seq) {
        if let Some(ast::Op::ScopeOp(scope)) = seq.first() {
            self.scope(scope, false);
            return;
        }
        self.seq(seq);
    }

    /// Go's `canon.script`.
    fn script(&mut self, s: &ast::Script) {
        for d in &s.decls {
            self.decl(d);
            self.ret();
        }
        for (k, stmt) in s.stmts.iter().enumerate() {
            if k > 0 {
                self.write(";");
                self.ret();
                self.flush();
            }
            self.head = true;
            self.first = true;
            self.stmt(stmt);
        }
    }

    /// Go's `canon.stmt`.
    fn stmt(&mut self, stmt: &ast::Stmt) {
        match stmt {
            ast::Stmt::QueryStmt(stmt) => self.query(&stmt.body),
            ast::Stmt::CreateTableStmt(stmt) => {
                if stmt.typ.is_some() {
                    self.write("create super table ");
                } else {
                    self.write("create table ");
                }
                if stmt.if_not_exists {
                    self.write("if not exists ");
                }
                self.write(&superdb::sup::quoted_string(&stmt.name.text));
                if !stmt.columns.is_empty() {
                    self.write(" (");
                    for (k, col) in stmt.columns.iter().enumerate() {
                        if k > 0 {
                            self.write(", ");
                        }
                        self.write(&format!("{} ", quoted_name(&col.name.name)));
                        self.typ(&col.typ);
                        if col.not_null {
                            self.write(" not null");
                        }
                    }
                    self.write(")");
                } else if let Some(t) = &stmt.typ {
                    self.write(" ");
                    self.typ(t);
                }
                if let Some(o) = &stmt.order_by {
                    self.write(" order by");
                    self.sort_exprs(&o.exprs);
                }
            }
            ast::Stmt::DropTableStmt(stmt) => {
                self.write("drop table ");
                if stmt.if_exists {
                    self.write("if exists ");
                }
                self.write(&superdb::sup::quoted_string(&stmt.name.text));
            }
            ast::Stmt::InsertStmt(stmt) => {
                self.write(&format!(
                    "insert into {}",
                    superdb::sup::quoted_string(&stmt.table.text)
                ));
                if !stmt.columns.is_empty() {
                    self.write(" (");
                    self.ids(&stmt.columns);
                    self.write(")");
                }
                self.ret();
                self.flush();
                self.head = true;
                self.first = true;
                self.query(&stmt.body);
            }
        }
    }

    fn sort_exprs(&mut self, sort_exprs: &[ast::SortExpr]) {
        for (i, s) in sort_exprs.iter().enumerate() {
            if i > 0 {
                self.write(",");
            }
            self.space();
            self.expr(Some(&s.expr));
            if let Some(order) = &s.order {
                self.write(&format!(" {}", order.name));
            }
            if let Some(nulls) = &s.nulls {
                self.write(&format!(" nulls {}", nulls.name));
            }
        }
    }

    fn op_args(&mut self, args: &[ast::OpArg]) {
        if args.is_empty() {
            return;
        }
        self.write(" (");
        for arg in args {
            match arg {
                ast::OpArg::ArgText(arg) => {
                    let v = quoted_name(&arg.value.text);
                    self.write(&format!(" {} {v}", arg.key));
                }
                ast::OpArg::ArgExpr(arg) => {
                    self.write(&format!(" {} ", arg.key));
                    self.expr(Some(&arg.value));
                }
            }
        }
        self.write(" )");
    }

    fn func_ref_as_call(&mut self, f: &ast::Expr) {
        match f {
            ast::Expr::FuncNameExpr(f) => self.write(&qualified_func_name(f)),
            ast::Expr::LambdaExpr(l) => self.lambda(l),
            _ => self.expr(Some(f)),
        }
    }

    fn array_elems(&mut self, elems: &[ast::ArrayElem]) {
        for (k, elem) in elems.iter().enumerate() {
            if k > 0 {
                self.write(",");
            }
            match elem {
                ast::ArrayElem::SpreadElem(x) => {
                    self.write("...");
                    self.expr(Some(&x.expr));
                }
                ast::ArrayElem::ExprElem(x) => self.expr(Some(&x.expr)),
            }
        }
    }

    fn binary(&mut self, e: &ast::BinaryExpr) {
        // The parser keeps IN and LIKE in the case they were written in.
        let op = e.op.to_lowercase();
        if op == "." && is_this(&e.lhs) {
            self.expr(Some(&e.rhs));
            return;
        }
        let (lhs, rhs) = operand_levels(&op);
        self.operand(&e.lhs, lhs);
        match op.as_str() {
            "and" | "or" | "in" | "not in" | "like" | "not like" => self.write(&format!(" {op} ")),
            _ => self.write(&op),
        }
        let start = self.s.len();
        self.operand(&e.rhs, rhs);
        if op == "-" {
            separate_minus(&mut self.s, start, false);
        }
    }

    fn maybe_write(&mut self, s: &str, b: bool) {
        if b {
            self.write(s);
        }
    }

    fn literal(&mut self, e: &ast::Primitive) {
        match e.typ.as_str() {
            "missing" | "none" | "null" => self.write(&e.typ),
            "string" | "error" => {
                self.write(&format!("\"{}\"", e.text));
            }
            "regexp" => {
                self.write(&format!("/{}/", e.text));
            }
            _ => self.write(&e.text),
        }
    }

    fn typ(&mut self, t: &ast::Type) {
        use ast::Type as T;
        super::grow(|| match t {
            T::TypePrimitive(t) => self.write(&t.name),
            T::TypeRecord(t) => {
                self.write("{");
                for (k, f) in t.fields.iter().enumerate() {
                    if k != 0 {
                        self.write(",");
                    }
                    let q = quoted_name(&f.name);
                    self.write(&format!("{q}:"));
                    self.typ(&f.typ);
                }
                self.write("}");
            }
            T::TypeArray(t) => {
                self.write("[");
                self.typ(&t.typ);
                self.write("]");
            }
            T::TypeSet(t) => {
                self.write("set[");
                self.typ(&t.typ);
                self.write("]");
            }
            T::TypeUnion(t) => {
                self.write("(");
                for (k, t) in t.types.iter().enumerate() {
                    if k != 0 {
                        self.write("|");
                    }
                    self.typ(t);
                }
                self.write(")");
            }
            T::TypeEnum(_) => self.write("TBD:ENUM"),
            T::TypeMap(t) => {
                self.write("map{");
                self.typ(&t.key_type);
                self.write(":");
                self.typ(&t.val_type);
                self.write("}");
            }
            T::TypeRef(t) => self.write(&t.name),
            T::TypeError(t) => {
                self.write("error(");
                self.typ(&t.typ);
                self.write(")");
            }
            T::TypeOption(t) => {
                self.write("option(");
                self.typ(&t.typ);
                self.write(")");
            }
            T::TypeTableRef(t) => {
                self.write(&format!("ref({},", t.table));
                self.typ(&t.typ);
                self.write(")");
            }
            T::TypeSuper(t) => {
                self.write("super(");
                self.typ(&t.typ);
                self.write(")");
            }
            T::TypeDecimal(t) => {
                self.write(&format!("decimal({},{})", t.precision, t.scale));
            }
            T::DateTypeHack(_) => self.write("date"),
        })
    }
}

/// Go's `isAggFunc`, as a test.
fn is_agg_func(e: &ast::Expr) -> bool {
    match e {
        ast::Expr::CallExpr(call) => {
            package_of_call(call).is_none()
                && matches!(&call.func, ast::Expr::FuncNameExpr(f) if super::functions::is_agg_func(&f.name))
        }
        _ => false,
    }
}

/// The identifier that `call` is a method call on, if any.  It may be a package,
/// whose function is called (e.g., `geo.count(x)`) rather than a built-in
/// function of the same name.
fn package_of_call(call: &ast::CallExpr) -> Option<&ast::ID> {
    match call.args.first() {
        Some(ast::Expr::IDExpr(id)) if call.method => Some(&id.id),
        _ => None,
    }
}

fn may_call_package(e: &ast::Expr) -> bool {
    matches!(e, ast::Expr::CallExpr(call) if package_of_call(call).is_some())
}

fn qualified_func_name(f: &ast::FuncNameExpr) -> String {
    if f.package.is_empty() {
        return f.name.clone();
    }
    format!("{}.{}", quoted_id(&f.package), quoted_id(&f.name))
}

/// Returns `name` as an identifier, in backticks if needed.
fn quoted_id(name: &str) -> String {
    if superdb::sup::is_identifier(name) {
        return name.to_string();
    }
    let s = superdb::sup::quoted_string(name);
    format!("`{}`", s[1..s.len() - 1].replace('`', "\\u0060"))
}

/// Go's `sfmt.IsBool`.
fn is_bool(e: &ast::Expr) -> bool {
    use ast::Expr as E;
    super::grow(|| match e {
        E::Primitive(e) => e.typ == "bool",
        E::UnaryExpr(e) => is_bool(&e.operand),
        E::BinaryExpr(e) => matches!(
            e.op.to_lowercase().as_str(),
            "and"
                | "or"
                | "in"
                | "not in"
                | "like"
                | "not like"
                | "=="
                | "!="
                | "<"
                | "<="
                | ">"
                | ">="
        ),
        E::CondExpr(e) => is_bool(&e.then) && is_bool(&e.else_),
        E::CallExpr(e) => {
            package_of_call(e).is_none()
                && matches!(&e.func, E::FuncNameExpr(f) if super::functions::has_bool_result(&f.name))
        }
        E::RegexpExpr(_) | E::GlobExpr(_) => true,
        _ => false,
    })
}

/// Go's `sfmt.IsSearch`.
fn is_search(e: &ast::Expr) -> bool {
    use ast::Expr as E;
    super::grow(|| match e {
        E::RegexpExpr(_) | E::GlobExpr(_) | E::SearchTermExpr(_) => true,
        E::BinaryExpr(e) if e.op == "and" || e.op == "or" => is_search(&e.lhs) || is_search(&e.rhs),
        E::UnaryExpr(e) => is_search(&e.operand),
        _ => false,
    })
}

fn is_this(e: &ast::Expr) -> bool {
    matches!(e, ast::Expr::IDExpr(id) if id.id.name == "this")
}

/// How tightly an expression binds in the grammar, from tightest to loosest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    Postfix,
    Cast,
    Unary,
    Concat,
    Multiply,
    Add,
    Compare,
    Not,
    And,
    Or,
    Coalesce,
    Cond,
}

fn expr_level(e: &ast::Expr) -> Level {
    use ast::Expr as E;
    match e {
        E::UnaryExpr(e) => unary_level(&e.op),
        E::BinaryExpr(e) => binary_level(&e.op),
        E::CondExpr(_) => Level::Cond,
        E::IsNullExpr(_) => Level::Compare,
        // A dot after a number would be part of it.
        E::Primitive(e) if e.typ.starts_with("int") || e.typ.starts_with("float") => Level::Cast,
        // The rest are delimited, as BetweenExpr is by its own parentheses.
        _ => Level::Postfix,
    }
}

pub(crate) fn unary_level(op: &str) -> Level {
    if op == "!" { Level::Not } else { Level::Unary }
}

pub(crate) fn binary_level(op: &str) -> Level {
    match op {
        "." | "?." => Level::Postfix,
        "::" => Level::Cast,
        "||" => Level::Concat,
        "*" | "/" | "%" => Level::Multiply,
        "+" | "-" => Level::Add,
        "and" => Level::And,
        "or" => Level::Or,
        "??" => Level::Coalesce,
        _ => Level::Compare,
    }
}

/// Returns the loosest levels that the left and right operands of `op` can
/// have without parentheses.
pub(crate) fn operand_levels(op: &str) -> (Level, Level) {
    match binary_level(op) {
        Level::Cast => (Level::Cast, Level::Postfix),
        Level::Multiply => (Level::Multiply, Level::Concat),
        Level::Add => (Level::Add, Level::Multiply),
        // Comparisons don't chain.
        Level::Compare => (Level::Add, Level::Add),
        // The rest are associative.
        level => (level, level),
    }
}

/// Inserts a space at `start`, which follows a minus sign, if the text there
/// begins with another, since "--" begins a comment, or, if `digits`, with a
/// number, since the sign would become part of it.  (That's harmless when the
/// number is all there is to negate.)
pub(crate) fn separate_minus(s: &mut String, start: usize, digits: bool) {
    let next = s[start..].chars().next();
    if next.is_some_and(|c| c == '-' || digits && (c == '.' || c.is_ascii_digit())) {
        s.insert(start, ' ');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The expression `text` in `values text`.
    fn parse_expr(text: &str) -> ast::Expr {
        let ast = crate::parser::parse_text(&format!("values {text}")).unwrap();
        match &ast.parsed()[..] {
            [ast::Op::ValuesOp(op)] => op.exprs[0].clone(),
            seq => panic!("{text}: not one values op: {} ops", seq.len()),
        }
    }

    /// The SQL subquery with a join and a group by, and Go's name for it.
    const SQL: &str = "(select t.a, count(*) as c from (values {a:1}) as t join (values {a:1}) as u on t.a=u.a where t.a>0 group by t.a having count(*)>0 order by t.a limit 1)";
    const SQL_GO: &str = "(  select t.a, count() as c\n  from (\n    values {a:1}\n  ) as t\n  inner join (\n    values {a:1}\n  ) as u on t.a=u.a\n  where t.a>0\n  group by t.a\n  having count()>0\n  order by t.a\n  limit 1\n)";

    #[test]
    fn subqueries_format_as_go_formats_them() {
        for (text, want) in [
            ("(select 1)", "(  select 1\n)"),
            ("[values 1]", "[  values 1\n]"),
            ("exists (select 1)", "exists(  select 1\n)"),
            ("1 in (select 1)", "1 in (  select 1\n)"),
            ("(values 1 | put x:=1)", "(  values 1\n  | put x:=1\n)"),
            (SQL, SQL_GO),
        ] {
            assert_eq!(ast_expr(&parse_expr(text)), want, "{text}");
        }
    }

    /// Operators nested in each other's operands parse to the same expression
    /// after they're formatted.
    #[test]
    fn nested_operators_keep_their_meaning() {
        // Every operand is in parentheses, which the AST doesn't keep.
        const TEMPLATES: &[&str] = &[
            "($).a",
            "($)?.a",
            "($)[($)]",
            "($)[($):($)]",
            "($).(string)",
            "($)::string",
            "-($)",
            "+($)",
            "!($)",
            "($)||($)",
            "($)*($)",
            "($)/($)",
            "($)+($)",
            "($)-($)",
            "($)==($)",
            "($)<($)",
            "($)~($)",
            "($) in ($)",
            "($) not in ($)",
            "($) like ($)",
            "($) is null",
            "($) is not null",
            "($) between ($) and ($)",
            "($) and ($)",
            "($) or ($)",
            "($)??($)",
            "($)?($):($)",
            "case when ($) then ($) else ($) end",
            "f(($))",
        ];
        // The expression's debug format without its locations.
        let tree = |text: &str| -> String {
            let debug = format!("{:?}", parse_expr(text));
            let mut parts = debug.split("Loc {");
            let first = parts.next().unwrap().to_string();
            parts.fold(first, |s, part| s + part.split_once('}').unwrap().1)
        };
        // Replaces the operand at `at` with `text` and the others with x.
        let fill = |template: &str, at: usize, text: &str| -> String {
            let mut parts = template.split('$');
            let first = parts.next().unwrap().to_string();
            parts.enumerate().fold(first, |s, (k, part)| {
                s + if k == at { text } else { "x" } + part
            })
        };
        for outer in TEMPLATES {
            for at in 0..outer.matches('$').count() {
                for inner in TEMPLATES {
                    // Formatting regroups chains of the associative operators.
                    let associative = ["||", "and", "or", "??"]
                        .iter()
                        .any(|op| outer.contains(op));
                    if associative && outer == inner && at == 1 {
                        continue;
                    }
                    for atom in ["x", "1", "-1", ".5", "-x"] {
                        // Negating a literal is formatted as a negative one.
                        if *inner == "-($)" && matches!(atom, "1" | ".5") {
                            continue;
                        }
                        // The brackets are since values (x)||y doesn't parse.
                        let text = format!("[{}]", fill(outer, at, &fill(inner, 0, atom)));
                        let formatted = ast_expr_one_line(&parse_expr(&text));
                        // A cast's type is formatted as a type value, which
                        // doesn't parse.
                        let formatted = formatted.replace("::<string>", "::string");
                        assert_eq!(
                            tree(&formatted),
                            tree(&text),
                            "{text} formatted as {formatted}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn subqueries_format_on_one_line() {
        for (text, want) in [
            ("(select 1)", "(select 1)"),
            ("[values 1]", "[values 1]"),
            ("exists (select 1)", "exists (select 1)"),
            ("1 in (select 1)", "1 in (select 1)"),
            ("(values 1 | put x:=1)", "(values 1 | put x:=1)"),
            (
                "(values 1 | sort this | head 1)",
                "(values 1 | sort this | head 1)",
            ),
            (
                SQL,
                "(select t.a, count() as c from (values {a:1}) as t inner join (values {a:1}) as u on t.a=u.a where t.a>0 group by t.a having count()>0 order by t.a limit 1)",
            ),
            (
                "(select (select 1) from (values 1) as t where exists (select 1))",
                "(select (select 1) from (values 1) as t where exists (select 1))",
            ),
            // Go panics on these operators (see port/DIVERGENCES.md).
            ("(values 1 | skip 1 | count)", "(values 1 | skip 1 | count)"),
            // Expressions without subqueries format as Go formats them.
            ("{a:1,\"b c\":[1,2]}", "{a:1,\"b c\":[1,2]}"),
        ] {
            assert_eq!(ast_expr_one_line(&parse_expr(text)), want, "{text}");
        }
    }
}
