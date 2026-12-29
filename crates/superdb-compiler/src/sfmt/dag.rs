//! Formatting a DAG as query-like text (`super compile -C -dag`).
//!
//! Go: `compiler/sfmt/dag.go` (`DAG`, `DAGExpr`, and `canonDAG`) with the
//! `formatter` of `format.go` and the `fieldchain` helper of `shared.go`.
//! The text is for people reading a compiled query: it isn't meant to
//! parse back into the same DAG.

use std::sync::Arc;

use superdb_dag as dag;

use crate::semantic::sfmt::{
    Level, binary_level, go_quote, operand_levels, quoted_name, separate_minus, unary_level,
};

/// Go's `sfmt.DAG`.
pub fn dag(main: &dag::Main) -> String {
    let mut d = CanonDag::new();
    if !main.types.bytes().is_empty() {
        // Resolve the IDs of type expressions so their types can be
        // formatted.
        if let Some(defs) = superdb::TypeDefs::from_bytes(main.types.bytes()) {
            let sctx = superdb::Context::new();
            d.types = Some(superdb::TypeDefsMapper::new(&sctx, Arc::new(defs)));
        }
    }
    d.main(main);
    d.flush();
    d.s
}

/// Go's `sfmt.DAGSeq`.
pub fn dag_seq(seq: &dag::Seq) -> String {
    dag(&dag::Main {
        types: dag::TypeDefs::default(),
        funcs: Vec::new(),
        materialized_defs: Vec::new(),
        body: seq.clone(),
    })
}

/// Go's `sfmt.DAGExpr`.
pub fn dag_expr(e: &dag::Expr) -> String {
    let mut d = CanonDag::new();
    d.expr(Some(e));
    d.flush();
    d.s
}

/// Go's `canonDAG` and the `formatter` it embeds.
struct CanonDag {
    s: String,
    indent: usize,
    tab: usize,
    need_tab: bool,
    need_ret: bool,
    head: bool,
    first: bool,
    /// Resolves the IDs of non-primitive types in type expressions; `None`
    /// if the DAG has no types table.
    types: Option<superdb::TypeDefsMapper>,
}

impl CanonDag {
    fn new() -> CanonDag {
        CanonDag {
            s: String::new(),
            indent: 0,
            tab: 2,
            need_tab: false,
            need_ret: false,
            head: true,
            first: true,
            types: None,
        }
    }

    // The formatter (Go: format.go).

    fn flush(&mut self) {
        if self.need_ret {
            self.s.push('\n');
            self.need_ret = false;
        }
    }

    fn write_tab(&mut self) {
        self.flush();
        for _ in 0..self.indent {
            self.s.push(' ');
        }
        self.need_tab = false;
    }

    fn write(&mut self, s: &str) {
        self.flush();
        if self.need_tab {
            self.write_tab();
        }
        self.s.push_str(s);
    }

    /// Writes `s`, if any, and indents what follows.
    fn open(&mut self, s: &str) {
        if !s.is_empty() {
            self.write(s);
        }
        self.indent += self.tab;
    }

    fn close(&mut self) {
        self.indent = self.indent.saturating_sub(self.tab);
    }

    fn ret(&mut self) {
        self.need_tab = true;
        self.need_ret = true;
    }

    fn space(&mut self) {
        self.write(" ");
    }

    fn maybe_write(&mut self, s: &str, b: bool) {
        if b {
            self.write(s);
        }
    }

    // Expressions.

    fn assignments(&mut self, assignments: &[dag::Assignment]) {
        for (k, a) in assignments.iter().enumerate() {
            if k > 0 {
                self.write(",");
            }
            if let Some(lhs) = &a.lhs {
                self.expr(Some(lhs));
                self.write(":=");
            }
            self.expr(a.rhs.as_ref());
        }
    }

    fn exprs(&mut self, exprs: &[dag::Expr]) {
        for (k, e) in exprs.iter().enumerate() {
            if k > 0 {
                self.write(", ");
            }
            self.expr(Some(e));
        }
    }

    /// Writes `e`, in parentheses if it binds more loosely than `max`.
    fn operand(&mut self, e: Option<&dag::Expr>, max: Level) {
        let parens = e.is_some_and(|e| expr_level(e) > max);
        self.maybe_write("(", parens);
        self.expr(e);
        self.maybe_write(")", parens);
    }

    fn expr(&mut self, e: Option<&dag::Expr>) {
        use dag::Expr as E;
        let Some(e) = e else {
            self.write("null");
            return;
        };
        match e {
            E::AggExpr(e) => {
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
            E::ArrayExpr(e) => {
                self.write("[");
                self.vector_elems(&e.elems);
                self.write("]");
            }
            E::DotExpr(e) => {
                self.operand(e.lhs.as_ref(), Level::Postfix);
                self.write(&format!("[{}]", go_quote(&e.rhs)));
            }
            E::BinaryExpr(e) => self.binary(e),
            E::CondExpr(e) => {
                self.write("(");
                self.expr(e.cond.as_ref());
                self.write(") ? ");
                self.expr(e.then.as_ref());
                self.write(" : ");
                self.expr(e.r#else.as_ref());
            }
            E::CallExpr(e) => {
                self.write(&e.tag);
                self.write("(");
                self.exprs(&e.args);
                self.write(")");
            }
            // Not in Go, which has no iterate.
            E::IterateCallExpr(e) => {
                self.write("iterate(");
                self.expr(e.expr.as_ref());
                if let Some(l) = &e.lambda {
                    self.write(&format!(", &{}", l.tag));
                }
                self.write(&format!(", {}", e.max));
                if let Some(d) = &e.done {
                    self.write(&format!(", &{}", d.tag));
                }
                self.write(")");
            }
            E::IndexExpr(e) => {
                self.operand(e.expr.as_ref(), Level::Postfix);
                self.write("[");
                self.expr(e.index.as_ref());
                self.write("]");
            }
            E::IsNullExpr(e) => {
                self.operand(e.expr.as_ref(), Level::Add);
                self.write(" IS NULL");
            }
            E::MatchExpr(e) => {
                // A case's input is shown only when it's a record (for a
                // named match or one with a with clause) and isn't the
                // matched value asserted to the case's type.
                self.write("match ");
                self.expr(e.expr.as_ref());
                for mc in &e.cases {
                    self.write(" when ");
                    self.expr(mc.r#type.as_ref());
                    if let Some(input @ E::RecordExpr(_)) = &mc.input {
                        self.write(" input ");
                        self.expr(Some(input));
                    }
                    self.write(" then ");
                    self.expr(mc.expr.as_ref());
                }
                if let Some(els) = &e.r#else {
                    self.write(" else ");
                    if let Some(input @ E::RecordExpr(_)) = &e.else_input {
                        self.write("input ");
                        self.expr(Some(input));
                        self.write(" ");
                    }
                    self.expr(Some(els));
                }
                self.write(" end");
            }
            E::TypeAssertExpr(e) => {
                self.operand(e.expr.as_ref(), Level::Postfix);
                if let Some(E::TypeExpr(t)) = &e.r#type {
                    let name = self.type_name(t.id);
                    self.write(&format!(".({name})"));
                } else {
                    self.write(".(");
                    self.expr(e.r#type.as_ref());
                    self.write(")");
                }
            }
            E::MapExpr(e) => {
                self.write("map{");
                for (k, entry) in e.entries.iter().enumerate() {
                    if k > 0 {
                        self.write(",");
                    }
                    self.expr(entry.key.as_ref());
                    self.write(":");
                    self.expr(entry.value.as_ref());
                }
                self.write("}");
            }
            E::PrimitiveExpr(e) => self.write(&e.value),
            E::RecordExpr(e) => {
                self.write("{");
                self.record_elems(&e.elems);
                self.write("}");
            }
            E::RegexpSearchExpr(e) => {
                self.write("regexp_search(r\"");
                self.write(&e.pattern);
                self.write("\", ");
                self.expr(e.expr.as_ref());
                self.write(")");
            }
            E::RegexpMatchExpr(e) => {
                self.write("regexp_match(/");
                self.write(&e.pattern);
                self.write("/, ");
                self.expr(e.expr.as_ref());
                self.write(")");
            }
            E::SearchExpr(e) => self.write(&format!("search({})", e.value)),
            E::StringMatchExpr(e) => {
                self.write(&format!("{}(", e.op));
                self.expr(e.expr.as_ref());
                self.write(&format!(", {})", superdb::sup::quoted_string(&e.literal)));
            }
            E::SetExpr(e) => {
                self.write("set[");
                self.vector_elems(&e.elems);
                self.write("]");
            }
            E::SliceExpr(e) => {
                self.operand(e.expr.as_ref(), Level::Postfix);
                self.write("[");
                if let Some(from) = &e.from {
                    self.operand(Some(from), Level::Add);
                }
                self.write(":");
                if let Some(to) = &e.to {
                    self.operand(Some(to), Level::Add);
                }
                self.write("]");
            }
            E::SubqueryExpr(e) => {
                if e.materialized {
                    self.write("materialized ");
                }
                self.open("(");
                self.head = true;
                self.seq(&e.body);
                self.close();
                self.write(")");
            }
            E::ThisExpr(e) => self.fieldchain(&e.chain),
            E::TypeExpr(e) => {
                let name = self.type_name(e.id);
                self.write(&format!("<{name}>"));
            }
            E::UnaryExpr(e) => match &e.operand {
                Some(E::IsNullExpr(isnull)) if e.op == "!" => {
                    self.operand(isnull.expr.as_ref(), Level::Add);
                    self.write(" IS NOT NULL");
                }
                operand => {
                    self.write(&e.op);
                    let start = self.s.len();
                    self.operand(operand.as_ref(), Level::Unary);
                    if e.op == "-" {
                        let literal = matches!(operand, Some(E::PrimitiveExpr(_)));
                        separate_minus(&mut self.s, start, !literal);
                    }
                }
            },
            // Go's default case, which names the expression's Go type.
            E::BadExpr(_) | E::MapCallExpr(_) => {
                let name = match e {
                    E::BadExpr(_) => "BadExpr",
                    _ => "MapCallExpr",
                };
                self.open(&format!("(unknown expr *dag.{name})"));
                self.close();
                self.ret();
            }
        }
    }

    /// Returns the formatted type whose ID is `id` or, if its type can't
    /// be resolved, "id:" followed by the ID (Go: `typeName`).
    fn type_name(&mut self, id: i64) -> String {
        if let Some(p) = u32::try_from(id).ok().and_then(superdb::Primitive::from_id) {
            return p.name().to_string();
        }
        let t = match (&mut self.types, u32::try_from(id)) {
            (Some(types), Ok(id32)) => types.lookup_type(id32),
            _ => None,
        };
        if let Some(t) = t {
            return superdb::sup::format_type(&t);
        }
        format!("id:{id}")
    }

    fn binary(&mut self, e: &dag::BinaryExpr) {
        if e.op == "." && is_this(e.lhs.as_ref()) {
            self.expr(e.rhs.as_ref());
            return;
        }
        let (lhs, rhs) = operand_levels(&e.op);
        self.operand(e.lhs.as_ref(), lhs);
        match e.op.as_str() {
            "in" | "and" | "or" => self.write(&format!(" {} ", e.op)),
            _ => self.write(&e.op),
        }
        let start = self.s.len();
        self.operand(e.rhs.as_ref(), rhs);
        if e.op == "-" {
            separate_minus(&mut self.s, start, false);
        }
    }

    fn record_elems(&mut self, elems: &[dag::RecordElem]) {
        for (k, elem) in elems.iter().enumerate() {
            if k > 0 {
                self.write(",");
            }
            match elem {
                dag::RecordElem::Field(f) => {
                    self.write(&quoted_name(&f.name));
                    self.write(":");
                    self.expr(f.value.as_ref());
                }
                dag::RecordElem::Spread(s) => {
                    self.write("...");
                    self.expr(s.expr.as_ref());
                }
            }
        }
    }

    fn vector_elems(&mut self, elems: &[dag::VectorElem]) {
        for (k, elem) in elems.iter().enumerate() {
            if k > 0 {
                self.write(",");
            }
            match elem {
                dag::VectorElem::Spread(s) => {
                    self.write("...");
                    self.expr(s.expr.as_ref());
                }
                dag::VectorElem::VectorValue(v) => self.expr(v.expr.as_ref()),
            }
        }
    }

    /// Go's `shared.fieldchain`.
    fn fieldchain(&mut self, chain: &dag::Chain) {
        if chain.is_empty() {
            self.write("this");
            return;
        }
        for (k, elem) in chain.iter().enumerate() {
            if elem.noneish || elem.nullish {
                if k == 0 {
                    self.write("this");
                }
                self.write(if elem.noneish { "?" } else { "!" });
                if k == 0 {
                    self.write(".");
                }
            }
            if k != 0 {
                self.write(".");
            }
            if superdb::sup::is_identifier(&elem.id) {
                self.write(&elem.id);
            } else {
                self.write(&format!("`{}`", elem.id));
            }
        }
    }

    // Operators.

    /// Starts an operator on a line of its own, piped from the previous
    /// one unless it heads its sequence.
    fn next(&mut self) {
        if self.first {
            self.first = false;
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

    fn seq(&mut self, seq: &dag::Seq) {
        for o in seq {
            self.op(o);
        }
    }

    /// Writes parallel paths, each in parentheses (for fork and scatter).
    fn paths(&mut self, name: &str, paths: &[dag::Seq]) {
        self.next();
        self.open(name);
        for seq in paths {
            self.ret();
            self.write("(");
            self.open("");
            self.head = true;
            self.seq(seq);
            self.close();
            self.ret();
            self.write(")");
        }
        self.close();
        self.flush();
    }

    fn op(&mut self, o: &dag::Op) {
        use dag::Op as O;
        match o {
            // Scanners in alphabetical order.
            O::CommitMetaScan(o) => {
                self.next();
                self.write(&format!("table {}@{}:{}", o.table, o.commit, o.meta));
                if o.tap {
                    self.write(" tap");
                }
            }
            O::DBMetaScan(o) => {
                self.next();
                self.write(&format!(":{}", o.meta));
            }
            O::FileScan(o) => {
                self.next();
                self.write("file ");
                for (i, p) in o.paths.iter().enumerate() {
                    if i > 0 {
                        self.write(", ");
                    }
                    self.write(p);
                    // Go indexes Formats by the path's position.
                    match o.formats.get(i).map(String::as_str) {
                        Some("") => {}
                        Some(f) => self.write(&format!(" format {f}")),
                        None => panic!("sfmt: FileScan has fewer formats than paths"),
                    }
                }
                if !o.delim.is_empty() {
                    self.write(&format!(" delim {}", superdb::sup::quoted_string(&o.delim)));
                }
                if !o.r#type.is_empty() {
                    self.write(&format!(" type {}", o.r#type));
                }
                self.pushdown(&o.pushdown);
            }
            O::HTTPScan(o) => {
                self.next();
                if !o.method.is_empty() && !o.method.eq_ignore_ascii_case("GET") {
                    self.write(&format!("{} {}", o.method.to_lowercase(), o.url));
                } else {
                    self.write(&format!("get {}", o.url));
                }
                if !o.format.is_empty() {
                    self.write(&format!(" format {}", o.format));
                }
                if !o.delim.is_empty() {
                    self.write(&format!(" delim {}", superdb::sup::quoted_string(&o.delim)));
                }
                if !o.r#type.is_empty() {
                    self.write(&format!(" type {}", o.r#type));
                }
            }
            O::ListerScan(o) => {
                self.next();
                self.open("lister");
                self.write(&format!(" table {} commit {}", o.table, o.commit));
                if let Some(p) = &o.key_pruner {
                    self.write(" pruner (");
                    self.expr(Some(p));
                    self.write(")");
                }
                self.close();
            }
            O::MaterializedScan(o) => {
                self.next();
                self.write(&format!("materialized {}", o.tag));
            }
            O::NullScan(_) => {
                self.next();
                self.write("null");
            }
            O::RobotScan(o) => {
                self.next();
                self.write("robot ");
                self.expr(o.expr.as_ref());
                if !o.format.is_empty() {
                    self.write(&format!(" format {}", o.format));
                }
                if !o.delim.is_empty() {
                    self.write(&format!(" delim {}", superdb::sup::quoted_string(&o.delim)));
                }
                for (label, e) in [
                    (" method ", &o.method),
                    (" headers ", &o.headers),
                    (" body ", &o.body),
                ] {
                    if let Some(e) = e {
                        self.write(label);
                        self.expr(Some(e));
                    }
                }
                if let Some(f) = &o.filter {
                    self.write(" filter (");
                    self.expr(Some(f));
                    self.write(")");
                }
            }
            O::SeqScan(o) => {
                self.next();
                self.open("seqscan");
                self.write(&format!(" table {}", o.table));
                if let Some(p) = &o.key_pruner {
                    self.write(" pruner (");
                    self.expr(Some(p));
                    self.write(")");
                }
                self.pushdown(&o.pushdown);
                self.close();
            }
            O::TableScan(o) => {
                self.next();
                self.write(&format!("table {}", o.id));
                if !o.r#type.is_empty() {
                    self.write(&format!(" type {}", o.r#type));
                }
            }
            O::TableMetaScan(o) => {
                self.next();
                self.write(&format!("table {}:{}", o.id, o.meta));
            }
            // Operators in alphabetical order.
            O::AggregateOp(o) => {
                self.next();
                self.open("aggregate");
                if o.partials_in {
                    self.write(" partials-in");
                }
                if o.partials_out {
                    self.write(" partials-out");
                }
                self.ret();
                self.open("");
                self.assignments(&o.aggs);
                if !o.keys.is_empty() {
                    self.write(" by ");
                    self.assignments(&o.keys);
                }
                if o.limit != 0 {
                    self.write(&format!(" -with limit {}", o.limit));
                }
                self.close();
                self.close();
            }
            O::CombineOp(_) => {
                self.next();
                self.write("combine");
            }
            O::CountOp(o) => {
                self.next();
                self.write("count {");
                if let Some(e) = &o.expr {
                    // Go asserts the expression is a record.
                    let dag::Expr::RecordExpr(r) = e else {
                        panic!("sfmt: CountOp expression isn't a record");
                    };
                    self.record_elems(&r.elems);
                    self.write(",");
                }
                self.write(&format!("{}}}", o.alias));
            }
            O::DebugOp(o) => {
                self.next();
                self.write("debug ");
                self.expr(o.expr.as_ref());
                if let Some(f) = &o.filter {
                    self.write(" filter (");
                    self.expr(Some(f));
                    self.write(")");
                }
            }
            O::DistinctOp(o) => {
                self.next();
                self.write("distinct ");
                self.expr(o.expr.as_ref());
            }
            O::DropOp(o) => {
                self.next();
                self.write("drop ");
                self.exprs(&o.args);
            }
            O::FilterOp(o) => {
                self.next();
                self.open("where ");
                self.expr(o.expr.as_ref());
                self.close();
            }
            O::ForkOp(o) => self.paths("fork", &o.paths),
            O::FuseOp(o) => {
                self.next();
                self.write(if o.complete { "superfuse" } else { "fuse" });
            }
            O::HashJoinOp(o) => {
                self.next();
                self.write(&format!(
                    "{} hashjoin as {{{},{}}} on ",
                    o.style, o.left_alias, o.right_alias
                ));
                self.expr(o.left_key.as_ref());
                self.write("==");
                self.expr(o.right_key.as_ref());
            }
            O::HeadOp(o) => {
                self.next();
                self.write(&format!("head {}", o.count));
            }
            O::JoinOp(o) => {
                self.next();
                self.open("");
                self.write(&format!(
                    "{} join as {{{},{}}}",
                    o.style, o.left_alias, o.right_alias
                ));
                if let Some(cond) = &o.cond {
                    self.write(" on ");
                    self.expr(Some(cond));
                }
                self.close();
            }
            O::LoadOp(o) => {
                self.next();
                self.write(&format!("load {}", o.table));
                if !o.branch.is_empty() {
                    self.write(&format!("@{}", o.branch));
                }
                if !o.author.is_empty() {
                    self.write(&format!(" author {}", o.author));
                }
                if !o.message.is_empty() {
                    self.write(&format!(" message {}", o.message));
                }
                if !o.meta.is_empty() {
                    self.write(&format!(" meta {}", o.meta));
                }
            }
            O::MergeOp(o) => {
                self.next();
                self.write("merge");
                self.sort_exprs(&o.exprs);
            }
            O::OutputOp(o) => {
                self.next();
                self.write(&format!("output {}", o.name));
            }
            O::PassOp(_) => {
                self.next();
                self.write("pass");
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
            O::ScatterOp(o) => self.paths("scatter", &o.paths),
            O::SkipOp(o) => {
                self.next();
                self.write(&format!("skip {}", o.count));
            }
            O::SlicerOp(_) => {
                self.next();
                self.open("slicer");
                self.close();
            }
            O::SortOp(o) => {
                self.next();
                self.write("sort");
                if o.reverse {
                    self.write(" -r");
                }
                self.sort_exprs(&o.exprs);
            }
            O::SwitchOp(o) => {
                self.next();
                self.open("switch");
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
                    self.open("");
                    self.head = true;
                    self.seq(&k.path);
                    self.close();
                    self.ret();
                    self.write(")");
                }
                self.close();
                self.flush();
            }
            O::TailOp(o) => {
                self.next();
                self.write(&format!("tail {}", o.count));
            }
            O::TopOp(o) => {
                self.next();
                self.write("top");
                if o.reverse {
                    self.write(" -r");
                }
                self.write(&format!(" {}", o.limit));
                self.sort_exprs(&o.exprs);
            }
            O::UniqOp(o) => {
                self.next();
                self.write("uniq");
                if o.cflag {
                    self.write(" -c");
                }
            }
            O::UnnestOp(o) => {
                self.next();
                self.write("unnest ");
                if !o.field.is_empty() {
                    self.write(&format!("field {} of ", quoted_name(&o.field)));
                }
                self.expr(o.expr.as_ref());
            }
            O::ValuesOp(o) => {
                self.next();
                self.write("values ");
                self.exprs(&o.exprs);
            }
            // Go's default case, which names the operator's Go type.
            O::InferOp(_) | O::DeleterScan(_) | O::DeleteScan(_) => {
                let name = match o {
                    O::InferOp(_) => "InferOp",
                    O::DeleterScan(_) => "DeleterScan",
                    _ => "DeleteScan",
                };
                self.next();
                self.open(&format!("unknown operator: *dag.{name}"));
                self.close();
            }
        }
    }

    fn scan_filter(&mut self, which: &str, sf: Option<&dag::ScanFilter>) {
        let Some(sf) = sf else { return };
        let Some(e) = &sf.expr else { return };
        self.ret();
        self.open("");
        self.open(which);
        self.project(&sf.projection, &sf.type_projection, &sf.type_paths, &[]);
        self.write(" (");
        self.ret();
        self.expr(Some(e));
        self.ret();
        self.close();
        self.ret();
        self.write(")");
        self.close();
    }

    fn pushdown(&mut self, p: &dag::Pushdown) {
        if p.unordered {
            self.write(" unordered");
        }
        if p.has_projection {
            self.project(
                &p.projection,
                &p.type_projection,
                &p.type_paths,
                &p.assert_projection,
            );
        }
        self.scan_filter("meta-filter", p.meta_filter.as_ref());
        self.scan_filter("search-filter", p.search_filter.as_ref());
        self.scan_filter("data-filter", p.data_filter.as_ref());
    }

    fn project(
        &mut self,
        fields: &[dag::Path],
        type_fields: &[dag::Path],
        type_paths: &[dag::TypePath],
        asserts: &[dag::AssertPath],
    ) {
        let items = self.projection_items(fields, type_fields, type_paths, asserts, -1);
        self.write(&format!(" project [{}]", items.join(",")));
    }

    /// Returns the items of a projection whose assertions have `parent` in
    /// `asserts` (see Go's `field.AssertPath`).  A path projected for its
    /// type is shown as typeof(path) or, if only its shallow type is needed
    /// and nothing in it, as shallowtypeof(path).  An assertion is shown as
    /// path.(T) followed by the items of its projection in brackets unless
    /// it needs all of the data.
    fn projection_items(
        &mut self,
        fields: &[dag::Path],
        type_fields: &[dag::Path],
        type_paths: &[dag::TypePath],
        asserts: &[dag::AssertPath],
        parent: i64,
    ) -> Vec<String> {
        let mut ss: Vec<String> = fields.iter().map(path_string).collect();
        for f in type_fields {
            let mut needs = type_paths.iter().filter(|t| t.path.starts_with(f));
            let shallow = needs
                .next()
                .is_some_and(|t| t.need == dag::TypeNeed::Shallow)
                && needs.next().is_none()
                && !fields.iter().any(|p| p.starts_with(f));
            let which = if shallow { "shallowtypeof" } else { "typeof" };
            ss.push(format!("{which}({})", path_string(f)));
        }
        for (i, a) in asserts.iter().enumerate() {
            if a.parent != parent {
                continue;
            }
            let mut s = format!("{}.({})", path_string(&a.path), self.type_name(a.type_id));
            if a.has_projection {
                let items = self.projection_items(
                    &a.projection,
                    &a.type_projection,
                    &[],
                    asserts,
                    i as i64,
                );
                s += &format!("[{}]", items.join(","));
            }
            ss.push(s);
        }
        // Go's slices.Sort compares strings bytewise, as Rust does.
        ss.sort();
        ss
    }

    fn main(&mut self, main: &dag::Main) {
        for f in &main.funcs {
            self.write(&format!("fn {}/{}(", f.tag, f.name));
            self.write(&f.params.join(", "));
            self.open("): (");
            self.ret();
            self.expr(f.expr.as_ref());
            self.close();
            self.ret();
            self.flush();
            self.write(")");
            self.ret();
            self.flush();
        }
        for (tag, m) in main.materialized_defs.iter().enumerate() {
            self.open(&format!("let {tag}/{} = materialized (", m.name));
            self.ret();
            self.flush();
            self.head = true;
            self.seq(&m.body);
            self.close();
            self.ret();
            self.flush();
            self.write(")");
            self.ret();
            self.flush();
            self.head = true;
            self.first = true;
        }
        self.head = true;
        self.seq(&main.body);
    }

    fn sort_exprs(&mut self, sort_exprs: &[dag::SortExpr]) {
        for (i, s) in sort_exprs.iter().enumerate() {
            if i > 0 {
                self.write(",");
            }
            self.space();
            self.expr(s.key.as_ref());
            self.write(&format!(" {} nulls {}", s.order.as_str(), s.nulls.as_str()));
        }
    }
}

fn expr_level(e: &dag::Expr) -> Level {
    use dag::Expr as E;
    match e {
        E::UnaryExpr(u) if matches!(u.operand, Some(E::IsNullExpr(_))) && u.op == "!" => {
            Level::Compare
        }
        E::UnaryExpr(e) => unary_level(&e.op),
        E::BinaryExpr(e) => binary_level(&e.op),
        E::CondExpr(_) => Level::Cond,
        E::IsNullExpr(_) => Level::Compare,
        _ => Level::Postfix,
    }
}

/// Go's `isDAGThis`.
fn is_this(e: Option<&dag::Expr>) -> bool {
    matches!(e, Some(dag::Expr::ThisExpr(t)) if t.chain.is_empty())
}

/// Go's `field.Path.String`.
fn path_string(p: &dag::Path) -> String {
    if p.is_empty() {
        "this".to_string()
    } else {
        p.join(".")
    }
}
