//! The semantic pass: translates the AST into the sem tree, resolving
//! names and checking types, and then generates the DAG from it.
//!
//! Go: `compiler/semantic` (one Rust file per Go file).  Go's translator
//! and checker are one [`Translator`] here, with the checker's methods in
//! `checker.rs` and `narrow.rs`.

pub mod astloc;
mod checker;
mod coerce;
mod compare;
mod dagen;
mod evaluator;
mod expr;
pub(crate) mod functions;
mod literal;
mod narrow;
mod nonempty;
mod op;
mod projection;
mod resolver;
mod schema;
mod scope;
pub mod sem;
mod semijoin;
pub(crate) mod sfmt;
mod sql;
mod typeconv;
mod untyped;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use superdb::{Context, Type};
use superdb_dag as dag;
use superdb_dag::Uuid;

use crate::compiler::Environment;
use crate::filetype::FileType;
use crate::parser::AST;
use crate::srcfiles::{ErrorList, List};

pub(crate) use astloc::Located;
use checker::CheckerState;
pub use op::UNUSED_INPUT;
pub(crate) use resolver::FuncDef;
use resolver::Resolver;
use scope::{Scope, ScopeRef};
use sem::Node;
use sql::SqlCte;

const DYNAMIC_HELP: &str = "You can:\n  check the type of each value instead:   \
     super -dynamic -c \"...\"";

/// Go's `semantic.Analyze`.
pub fn analyze(p: &AST, env: &Environment, ext_input: bool) -> Result<dag::Main, ErrorList> {
    let mut owned;
    let p = if ext_input {
        owned = p.clone();
        owned.prepend_file_scan(&["stdio:stdin".to_string()]);
        &owned
    } else {
        p
    };
    let mut t = Translator::new(Reporter::new(p.files().clone()), env.clone());
    t.push_errs();
    let parsed = p.parsed().clone();
    t.bare_star = untyped::is_bare_star(&parsed);
    let (mut seq, _) = t.seq(&parsed, Type::NULL);
    let errs = t.pop_errs();
    t.flush_errs(errs);
    t.report_pending_refusals();
    // A failed mustEval that left no error would give a DAG that silently
    // differs from Go's.
    debug_assert!(
        !t.must_eval_failed || t.reporter.check().is_err(),
        "mustEval failed without an error"
    );
    if t.reporter.only_mixed() && t.scanned && !env.is_attached() {
        // The error is only that some of a JSON column's values are of
        // another type, so the query may be wanted for those that aren't.
        let dynamic = Environment {
            dynamic: true,
            ..env.clone()
        };
        if analyze(p, &dynamic, false).is_ok() {
            t.reporter.files.set_help(DYNAMIC_HELP);
        }
    }
    t.reporter.check()?;
    if !has_source(&seq) {
        if env.is_attached() && seq.is_empty() {
            t.reporter.add_error_at("query text is missing", -1, -1);
            t.reporter.check()?;
        }
        // Without a database, this is a local query and there's no
        // external input (i.e., no command-line file args).
        seq.insert(0, sem::Op::NullScan(sem::NullScan { node: sem::NONE }));
    }
    let types = t.get_types();
    let funcs = std::mem::take(&mut t.resolver.funcs);
    let mdefs = std::mem::take(&mut t.materialized_defs);
    let mut main = dagen::Dagen::new(&mut t.reporter, Some(&t.written_tables))
        .assemble(&seq, types, &funcs, &mdefs);
    // deref must see the rows that the semi-joins do.
    main.ref_commits = std::mem::take(&mut t.semi_join_commits)
        .into_iter()
        .filter(|(table, _)| !t.written_tables.contains(table))
        .collect();
    if env.fuse_input {
        fuse_input_main(&mut main);
    }
    t.reporter.check()?;
    Ok(main)
}

fn fuse_input_main(main: &mut dag::Main) {
    fuse_input_seq(&mut main.body);
    for f in &mut main.funcs {
        if let Some(e) = &mut f.expr {
            fuse_input_expr(e);
        }
    }
    for d in &mut main.materialized_defs {
        fuse_input_seq(&mut d.body);
    }
}

/// Go's `fuseInput` applied by `dag.WalkT` to every seq in the DAG.
fn fuse_input_seq(seq: &mut dag::Seq) {
    // Rebuild the seq in one pass (inserting into it is quadratic in a
    // long seq).
    for mut op in std::mem::take(seq) {
        fuse_input_op(&mut op);
        let scan = matches!(
            op,
            dag::Op::FileScan(_)
                | dag::Op::HTTPScan(_)
                | dag::Op::TableScan(_)
                | dag::Op::RobotScan(_)
        );
        seq.push(op);
        if scan {
            seq.push(dag::FuseOp { complete: true }.into());
        }
    }
}

fn fuse_input_op(op: &mut dag::Op) {
    dagen::visit_op_seqs(op, &mut |s| fuse_input_seq(s));
    dagen::visit_op_exprs(op, &mut |e| {
        if let Some(e) = e {
            fuse_input_expr(e)
        }
    });
}

fn fuse_input_expr(e: &mut dag::Expr) {
    if let dag::Expr::SubqueryExpr(s) = e {
        fuse_input_seq(&mut s.body);
    }
    dagen::visit_expr_children(e, &mut |c| {
        if let Some(c) = c {
            fuse_input_expr(c)
        }
    });
}

/// Go's `HasSource`.
pub fn has_source(seq: &sem::Seq) -> bool {
    let Some(first) = sem::first_op(seq) else {
        return false;
    };
    use sem::Op::*;
    grow(|| match first {
        FileScan(_) | HTTPScan(_) | TableScan(_) | DBMetaScan(_) | TableMetaScan(_)
        | CommitMetaScan(_) | DeleteScan(_) | MaterializedScan(_) | NullScan(_) => true,
        Fork(op) => op.paths.iter().all(has_source),
        _ => false,
    })
}

/// Reports whether the results of `seq` depend on its input.  A file scan's
/// do, since it runs once per value of its input.
pub fn reads_input(seq: &sem::Seq) -> bool {
    let Some(first) = sem::first_op(seq) else {
        return true;
    };
    use sem::Op::*;
    grow(|| match first {
        FileScan(_) => true,
        Fork(op) => op.paths.iter().any(reads_input),
        _ => !has_source(seq),
    })
}

/// Go's `reporter`: collects errors in the source files' error list.
pub struct Reporter {
    files: List,
    /// The number of errors that are type mismatches for only some of the
    /// types that a value may have.
    mixed: usize,
}

impl Reporter {
    pub fn new(files: List) -> Reporter {
        Reporter { files, mixed: 0 }
    }

    pub fn error(&mut self, n: Node, msg: &str) {
        self.files.add_error(msg, n.pos(), n.end());
    }

    /// A type error, which `mixed` says is one for only some of the types
    /// that a value may have.
    pub fn type_error(&mut self, n: Node, msg: &str, mixed: bool) {
        self.error(n, msg);
        self.mixed += usize::from(mixed);
    }

    /// Whether there are errors and all of them are mixed type errors.
    fn only_mixed(&self) -> bool {
        self.mixed > 0 && self.mixed == self.files.error_count()
    }

    /// An error with what to do about it.
    pub fn error_help(&mut self, n: Node, msg: &str, help: &str) {
        self.files.add_error_help(msg, help, n.pos(), n.end());
    }

    /// Go's `AddError`: an error at a position (-1 for none).
    pub fn add_error_at(&mut self, msg: &str, pos: i64, end: i64) {
        self.files.add_error(msg, pos, end);
    }

    pub fn has_error_within(&self, n: Node) -> bool {
        self.files.has_error_within(n.pos(), n.end())
    }

    pub fn check(&self) -> Result<(), ErrorList> {
        self.files.error()
    }

    pub fn files(&self) -> &List {
        &self.files
    }
}

/// Go's `materializedDef`.
#[derive(Clone, Debug)]
pub struct MaterializedDef {
    pub name: String,
    pub body: sem::Seq,
    pub typ: Option<Type>,
    /// Some for a definition hoisted from a subquery expression; the key
    /// is the subquery's AST node if it's explicitly materialized.
    pub subquery: Option<Option<Node>>,
}

/// Go's `opDecl`.
pub struct OpDecl {
    pub ast: Option<Arc<crate::ast::OpDecl>>,
    pub scope: Option<ScopeRef>,
    pub bad: bool,
}

/// Go's translator, with the checker's state.
pub struct Translator {
    pub reporter: Reporter,
    pub resolver: Resolver,
    pub checker: CheckerState,
    /// Go's `opCnt`, keyed by the address of the op declaration.
    pub op_cnt: HashMap<usize, i64>,
    pub op_stack: Vec<String>,
    pub cte_stack: Vec<Rc<std::cell::RefCell<SqlCte>>>,
    pub env: Environment,
    pub scope: ScopeRef,
    pub sctx: Context,
    pub defs: Context,
    pub materialized_defs: Vec<MaterializedDef>,
    /// Whether the expression being translated is evaluated on the rows of the
    /// SQL scope, not in an operator of a subquery or the like.
    pub on_sql_rows: bool,
    /// Go's `aggArgType`.
    pub agg_arg_type: Option<Type>,
    /// The tables that the query puts or loads rows into.
    pub written_tables: HashSet<Uuid>,
    /// The commit of each branch looked up so far, by table and name.
    commits: HashMap<(Uuid, String), Uuid>,
    /// The type of each table looked up so far, by table and commit.
    row_types: HashMap<(Uuid, Uuid), Option<Type>>,
    /// The type of each file that SQL names, by path, format and delimiter.
    file_types: HashMap<(String, String, String), Result<FileType, String>>,
    /// The files and the type of each glob that SQL names, by pattern,
    /// format and delimiter.
    globs: HashMap<(String, String, String), op::GlobFiles>,
    /// Whether `-json.maps` gives a file's columns, by path, format and
    /// delimiter (see `FileTyper::typed_with_json_maps`).
    json_maps: std::cell::RefCell<HashMap<(String, String, String), bool>>,
    /// Whether a JSON file was scanned for its type because SQL names it.
    pub scanned: bool,
    /// Whether the query is just `SELECT * FROM t`.
    pub bare_star: bool,
    /// The tables that semi-joins scan and the commit they're scanned at.
    semi_join_commits: BTreeMap<Uuid, Uuid>,
    /// The names of type declarations that failed.  Go binds them to
    /// `missing`, so a later reference resolves; the Rust context forgets
    /// them (see port/DIVERGENCES.md), so the translator remembers them to
    /// resolve such a reference without another error.
    pub failed_type_names: std::collections::HashSet<String>,
    /// Refusals of compile-time evaluation that needs a part of the
    /// runtime that isn't ported (see evaluator.rs), held back
    /// because the checker holds an error within the expression.  The
    /// checker may yet drop that error, so when analysis finishes, each
    /// refusal whose expression has no reported error is reported.
    pub pending_refusals: Vec<(Node, String)>,
    /// Whether a mustEval failed, which must leave an error behind (see
    /// `analyze`).
    pub must_eval_failed: bool,
    /// The operators translated so far, counting each expansion of an
    /// operator declaration, function bodies and constants' queries, which
    /// [`MAX_OPS`] bounds.
    pub ops: usize,
    /// Whether the ops being translated are in the body of an operator that
    /// gets input, which the seq they're added to doesn't show.
    pub in_body: bool,
}

/// The most operators a query may translate to.  (Go has no limit.)
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub const MAX_OPS: usize = usize::MAX;
/// In a browser, each operator pulls from the one before it, a few frames
/// deeper on the JavaScript engine's stack, which some 3,000 in a row
/// overflow.  Counting them is a bound, not a measure: operators that
/// aren't in a row don't nest.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub const MAX_OPS: usize = 1_000;

impl Translator {
    pub fn new(reporter: Reporter, env: Environment) -> Translator {
        Translator {
            reporter,
            resolver: Resolver::new(),
            checker: CheckerState::new(),
            op_cnt: HashMap::new(),
            op_stack: Vec::new(),
            cte_stack: Vec::new(),
            env,
            scope: Scope::new(None),
            sctx: Context::new(),
            defs: Context::new(),
            materialized_defs: Vec::new(),
            on_sql_rows: false,
            agg_arg_type: None,
            written_tables: HashSet::new(),
            commits: HashMap::new(),
            row_types: HashMap::new(),
            file_types: HashMap::new(),
            globs: HashMap::new(),
            json_maps: Default::default(),
            scanned: false,
            bare_star: false,
            semi_join_commits: BTreeMap::new(),
            failed_type_names: std::collections::HashSet::new(),
            pending_refusals: Vec::new(),
            must_eval_failed: false,
            ops: 0,
            in_body: false,
        }
    }

    /// The commit at the tip of branch `branch` of `table`, which is the
    /// same throughout the query even if the branch moves as the query is
    /// compiled.
    pub fn commit_object(&mut self, table: Uuid, branch: &str) -> Result<Uuid, String> {
        let key = (table, branch.to_string());
        if let Some(commit) = self.commits.get(&key) {
            return Ok(*commit);
        }
        let commit = self.env.commit_object(table, branch)?;
        self.commits.insert(key, commit);
        Ok(commit)
    }

    /// The fused type of the data of `table` at `commit`, or `None` if it
    /// can't be determined statically.
    fn row_type(&mut self, table: Uuid, commit: Uuid) -> Result<Option<Type>, String> {
        if let Some(typ) = self.row_types.get(&(table, commit)) {
            return Ok(typ.clone());
        }
        let typ = self.env.table_type(&self.sctx, table, commit)?;
        self.row_types.insert((table, commit), typ.clone());
        Ok(typ)
    }

    pub fn error(&mut self, n: impl Located, msg: impl AsRef<str>) {
        let n = n.loc();
        self.reporter.error(n, msg.as_ref());
    }

    pub fn has_errors(&self) -> bool {
        self.reporter.check().is_err()
    }

    pub fn enter_scope(&mut self) {
        self.scope = Scope::new(Some(self.scope.clone()));
    }

    pub fn exit_scope(&mut self) {
        let parent = self.scope.borrow().parent.clone().expect("scope parent");
        self.scope = parent;
    }

    pub fn get_types(&self) -> Vec<u8> {
        self.defs.type_defs_snapshot().bytes()
    }

    pub fn unknown(&self) -> Type {
        Type::ANY
    }
}

/// Go's `opCycleError`.
pub fn op_cycle_error(ops: &[String]) -> String {
    format!("operator cycle found: {}", ops.join(" -> "))
}

/// Go's `badType`, a null type distinct from `super.TypeNull` that marks
/// the type of something that failed to translate.  Here it's a named
/// type of null in a context of its own, which acts as null in the checks
/// that look through named types and is identified by [`is_bad_type`].
pub fn bad_type() -> Type {
    static BAD: OnceLock<Type> = OnceLock::new();
    BAD.get_or_init(|| {
        Context::new()
            .lookup_type_named("bad", &Type::NULL)
            .expect("bad type")
    })
    .clone()
}

pub fn is_bad_type(t: &Type) -> bool {
    match (t, &bad_type()) {
        (Type::Named(a), Type::Named(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

/// Go's `isUnknown`.
pub fn is_unknown(t: &Type) -> bool {
    coerce::is_unknown(t)
}

pub fn is_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

/// When less stack than this remains, recursion moves to a new segment.
const STACK_RED_ZONE: usize = 128 * 1024;
pub(crate) const STACK_SEGMENT: usize = 4 * 1024 * 1024;

/// Runs `f` on a stack with room to recurse.
pub fn grow<R>(f: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(STACK_RED_ZONE, STACK_SEGMENT, f)
}

/// Whether less than [`STACK_RED_ZONE`] of stack remains.
pub(crate) fn stack_low() -> bool {
    stacker::remaining_stack().is_none_or(|r| r < STACK_RED_ZONE)
}

/// The funcs map's type (Go's `map[string]*funcDef`).
pub type Funcs = BTreeMap<String, FuncDef>;
