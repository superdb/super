//! rungen, which builds the runtime's operators from a compiled DAG (Go's
//! `compiler/rungen`, the vector runtime's half: `vop.go` and
//! `vexpr.go`).
//!
//! Only the operators and expressions of PORT.md's P1 slice are here.
//! Anything else is rejected with an error that names it, so a query
//! never runs with part of its DAG ignored.

mod aggregate;
mod db;
mod recordops;
mod search;
mod subquery;
mod udf;

pub use db::{Database, DbBuilder, no_database};
pub use udf::QueryState;

use std::collections::HashMap;
use std::sync::Arc;

use superdb_dag as dag;
use superdb_vector::{Any, Error as ErrorVec, Null, to_values};

use crate::context::{Context, unsupported_error};
use crate::error::{Error, Result};
use crate::exec::Environment;
use crate::expr::call::Call;
use crate::expr::compare::Compare;
use crate::expr::dot::{DotEntity, DotExpr, new_dotted_expr};
use crate::expr::function;
use crate::expr::hashkey::{HashKey, JoinTupleKey};
use crate::expr::index::Index;
use crate::expr::inexpr::{In, IsNull};
use crate::expr::listexpr::{ArrayExpr, Entry, ListElem, MapExpr, SetExpr};
use crate::expr::literal::Literal;
use crate::expr::logic::{And, Not, Or};
use crate::expr::recordexpr::{RecordElem, RecordExpr};
use crate::expr::semijoin::SemiJoin;
use crate::expr::slice::Slice;
use crate::expr::sortcmp::{Comparator, SortExpr};
use crate::expr::typeassert::TypeAssert;
use crate::expr::{Arith, BoxEval, Conditional, Grow, Noneish, UnaryMinus};
use crate::op::Unnest;
use crate::op::hashjoin::Style;
use crate::op::{
    Combine, Count, ExprSwitch, FileScan, Filter, Fork, HashJoin, Head, Merge, NestedLoopJoin,
    Output, Outputs, Switch, Tail, Values,
};
use crate::vio::{BoxPuller, VecPuller};

/// Builds a query's operators (Go's `rungen.Builder`).
pub struct Builder {
    rctx: Arc<Context>,
    env: Arc<Environment>,
    /// Where output and debug operators send values; `None` discards
    /// them (Go's nil `outputs`, at compile time).
    outputs: Option<Arc<Outputs>>,
    /// The DAG's type table, which `mapper` reads.
    typedefs: Option<Arc<superdb::TypeDefs>>,
    mapper: Option<superdb::TypeDefsMapper>,
    /// The DAG's functions and materialized queries.
    defs: udf::Defs,
    /// The functions whose bodies are being compiled, with the depth of
    /// each (see [`Builder::compile_udf`]).
    udf_depths: HashMap<String, usize>,
    /// The state the query will own, until it takes it (see
    /// [`Builder::take_state`]).  Builders that compile the bodies of
    /// recursive calls while the query runs have none.
    state: Option<udf::QueryState>,
    /// What the query's deleters match (Go's `deletes`).
    deletes: Arc<crate::exec::Deletes>,
    /// The builder of the query's database operators, once one is needed,
    /// which the builders of recursive calls share.
    db: Arc<std::sync::OnceLock<Arc<dyn DbBuilder>>>,
    /// What the query's scans have read and skipped (Go's `progress`),
    /// which the builders of recursive calls share.
    progress: Arc<superdb::progress::Meter>,
}

impl Builder {
    /// Go's `NewBuilder`.
    pub fn new(rctx: &Arc<Context>, env: Arc<Environment>, outputs: Arc<Outputs>) -> Builder {
        Builder {
            rctx: rctx.clone(),
            env,
            outputs: Some(outputs),
            typedefs: None,
            mapper: None,
            defs: udf::Defs::default(),
            udf_depths: HashMap::new(),
            state: None,
            deletes: Arc::default(),
            db: Arc::default(),
            progress: Arc::default(),
        }
    }

    /// What the query's scans have read and skipped (Go's `Meter`).
    pub fn progress(&self) -> &Arc<superdb::progress::Meter> {
        &self.progress
    }

    /// The query's context.
    pub fn rctx(&self) -> &Arc<Context> {
        &self.rctx
    }

    /// The builder of the query's database operators (see [`Database`]).
    fn db(&mut self) -> Result<Arc<dyn DbBuilder>> {
        if let Some(db) = self.db.get() {
            return Ok(db.clone());
        }
        let Some(database) = &self.env.db else {
            return Err(no_database());
        };
        Ok(self
            .db
            .get_or_init(|| database.new_builder(&self.rctx, &[]))
            .clone())
    }

    /// The data objects the query's deleters match (Go's `Deletes`).
    pub fn deletes(&self) -> &Arc<crate::exec::Deletes> {
        &self.deletes
    }

    fn sctx(&self) -> &superdb::Context {
        &self.rctx.sctx
    }

    /// Builds `main` and returns the leaves of its flowgraph, each ending
    /// in an output operator, for the mux to pull (Go's `Build`).
    pub fn build(&mut self, main: &dag::Main) -> Result<Vec<BoxPuller>> {
        if !is_entry(&main.body, true) {
            return Err(Error::new(
                "internal error: DAG entry point is not a data source",
            ));
        }
        self.init(&main.types, &main.funcs, &main.materialized_defs)?;
        if let Some(database) = &self.env.db {
            self.db
                .get_or_init(|| database.new_builder(&self.rctx, &main.ref_commits));
        }
        // A leaf is missing when an output operator has no parent.
        self.compile_seq(&main.body, Vec::new())
    }

    /// Go's `init`: the DAG's type table, functions and materialized
    /// queries.
    fn init(
        &mut self,
        types: &dag::TypeDefs,
        funcs: &[dag::FuncDef],
        materialized_defs: &[dag::MaterializedDef],
    ) -> Result<()> {
        let types = &types.0;
        if !types.is_empty() {
            let Some(defs) = superdb::TypeDefs::from_bytes(types) else {
                return Err(Error::new(format!("bad typedefs: {types:?}")));
            };
            let defs = Arc::new(defs);
            self.mapper = Some(superdb::TypeDefsMapper::new(self.sctx(), defs.clone()));
            self.typedefs = Some(defs);
        }
        let (defs, state) = udf::Defs::new(funcs, materialized_defs);
        self.defs = defs;
        self.state = Some(state);
        Ok(())
    }

    /// Go's `compileVamSeq`.
    fn compile_seq(
        &mut self,
        seq: &dag::Seq,
        mut parents: Vec<BoxPuller>,
    ) -> Result<Vec<BoxPuller>> {
        // Forks and switches nest sequences as deeply as the parser
        // allows.
        superdb_vector::stack::grow(|| {
            for o in seq {
                parents = self.compile(o, parents)?;
            }
            Ok(parents)
        })
    }

    /// Go's `compileVam`.  An empty result stands for Go's nil leaf.
    fn compile(&mut self, o: &dag::Op, parents: Vec<BoxPuller>) -> Result<Vec<BoxPuller>> {
        use dag::Op;
        match o {
            Op::CombineOp(_) => Ok(self.combine(parents).into_iter().collect()),
            Op::ForkOp(f) => {
                let parent = self.combine(parents);
                self.compile_fork(f, parent)
            }
            Op::MergeOp(m) => {
                let exprs = self.compile_sort_exprs(&m.exprs)?;
                let cmp = Comparator::new(&self.rctx, exprs);
                Ok(vec![Box::new(Merge::new(&self.rctx, parents, cmp))])
            }
            Op::SwitchOp(s) => {
                let parent = need(self.combine(parents))?;
                match &s.expr {
                    Some(e) => self.compile_expr_switch(s, e, parent),
                    None => self.compile_switch(s, parent),
                }
            }
            Op::HashJoinOp(o) => {
                let (left, right) = join_parents(parents)?;
                let left_key = self.compile_join_key(&o.left_key, o.tuple)?;
                let right_key = self.compile_join_key(&o.right_key, o.tuple)?;
                let join = HashJoin::new(
                    &self.rctx,
                    Style::parse(&o.style)?,
                    left,
                    right,
                    left_key,
                    right_key,
                    &o.left_alias,
                    &o.right_alias,
                )?;
                Ok(vec![Box::new(join)])
            }
            Op::JoinOp(o) => {
                let (left, right) = join_parents(parents)?;
                let style = Style::parse(&o.style)?;
                let cond = match &o.cond {
                    Some(e) => Some(self.compile_expr(e)?),
                    // Go would crash on its first pull.
                    None if style != Style::Cross => {
                        return Err(Error::new("internal error: join has no condition"));
                    }
                    None => None,
                };
                let join = NestedLoopJoin::new(
                    &self.rctx,
                    left,
                    right,
                    style,
                    &o.left_alias,
                    &o.right_alias,
                    cond,
                );
                Ok(vec![Box::new(join)])
            }
            Op::ScatterOp(o) => {
                let parent = self.combine(parents);
                self.compile_scatter(o, parent)
            }
            o => {
                let parent = self.combine(parents);
                Ok(self.compile_leaf(o, parent)?.into_iter().collect())
            }
        }
    }

    /// Go's `compileVamScatter`: each path pulls from the one parent, so
    /// the paths share its vectors between them (e.g., the partitions of a
    /// table that its scanners scan in parallel).  Go gives the paths of a
    /// file scan concurrent pullers of their own; here they share the scan.
    fn compile_scatter(
        &mut self,
        scatter: &dag::ScatterOp,
        parent: Option<BoxPuller>,
    ) -> Result<Vec<BoxPuller>> {
        let parent = parent.ok_or_else(|| {
            Error::new("internal error: scatter operator requires a single parent")
        })?;
        let parents: Vec<BoxPuller> = if scatter.paths.len() > 1 {
            crate::vio::SharedPuller::new(parent, scatter.paths.len())
                .into_iter()
                .map(|p| Box::new(p) as BoxPuller)
                .collect()
        } else {
            vec![parent]
        };
        let mut exits = Vec::new();
        for (seq, p) in scatter.paths.iter().zip(parents) {
            exits.extend(self.compile_seq(seq, vec![p])?);
        }
        Ok(exits)
    }

    /// Go's `combineVam`.
    fn combine(&self, mut parents: Vec<BoxPuller>) -> Option<BoxPuller> {
        match parents.len() {
            0 => None,
            1 => parents.pop(),
            _ => Some(Box::new(Combine::new(&self.rctx, parents))),
        }
    }

    /// Go's `compileVamFork`.
    fn compile_fork(
        &mut self,
        fork: &dag::ForkOp,
        parent: Option<BoxPuller>,
    ) -> Result<Vec<BoxPuller>> {
        let f = parent.map(|p| Fork::new(&self.rctx, p));
        let mut exits = Vec::new();
        for seq in &fork.paths {
            let mut parents: Vec<BoxPuller> = Vec::new();
            if let Some(f) = &f
                && !is_entry(seq, false)
            {
                parents.push(Box::new(f.add_branch()));
            }
            exits.extend(self.compile_seq(seq, parents)?);
        }
        Ok(exits)
    }

    /// Compiles the key of a side of a hash join, which is a record of the
    /// keys of its equalities if `tuple`.
    fn compile_join_key(&mut self, e: &Option<dag::Expr>, tuple: bool) -> Result<BoxEval> {
        let Some(dag::Expr::RecordExpr(rec)) = e.as_ref().filter(|_| tuple) else {
            return self.compile_expr_opt(e);
        };
        let mut elems = Vec::with_capacity(rec.elems.len());
        for elem in &rec.elems {
            let dag::RecordElem::Field(f) = elem else {
                return Err(Error::new("internal error: bad join key"));
            };
            elems.push((f.name.clone(), self.compile_expr_opt(&f.value)?));
        }
        Ok(Box::new(JoinTupleKey::new(&self.rctx, elems)))
    }

    /// Go's `compileTupleKey`: compiles the key of a distinct.  If `tuple`
    /// is true, the key is a record that stands for several keys (the
    /// columns of a SQL DISTINCT), so each of its fields is compiled as a
    /// hash key, e.g., so an option in it matches its payload as it does in
    /// a single key.  Unlike in a join's key, a null in it equals a null.
    fn compile_tuple_key(&mut self, e: &Option<dag::Expr>, tuple: bool) -> Result<BoxEval> {
        let Some(e) = e else {
            return Err(Error::new("null expression not allowed"));
        };
        let dag::Expr::RecordExpr(rec) = e else {
            return self.compile_expr(e);
        };
        if !tuple
            || !rec
                .elems
                .iter()
                .all(|elem| matches!(elem, dag::RecordElem::Field(_)))
        {
            return self.compile_expr(e);
        }
        let mut elems = Vec::with_capacity(rec.elems.len());
        for elem in &rec.elems {
            if let dag::RecordElem::Field(f) = elem {
                let key = self.compile_expr_opt(&f.value)?;
                elems.push(RecordElem::Field(
                    f.name.clone(),
                    Box::new(HashKey::new(&self.rctx, key)),
                ));
            }
        }
        Ok(Box::new(RecordExpr::new(&self.rctx, elems)))
    }

    /// Go's `compileVamExprSwitch`.
    fn compile_expr_switch(
        &mut self,
        swtch: &dag::SwitchOp,
        e: &dag::Expr,
        parent: BoxPuller,
    ) -> Result<Vec<BoxPuller>> {
        let e = self.compile_expr(e)?;
        let s = ExprSwitch::new(&self.rctx, parent, e);
        let mut exits = Vec::new();
        for c in &swtch.cases {
            let val = match &c.expr {
                Some(e) => {
                    let mut e = self.compile_expr(e)?;
                    let val = self.eval_at_compile_time(&mut e)?;
                    if is_error_value(&val) {
                        return Err(Error::new("switch case is not a constant expression"));
                    }
                    Some(val)
                }
                None => None,
            };
            let route: BoxPuller = Box::new(s.add_case(val.as_ref())?);
            exits.extend(self.compile_seq(&c.path, vec![route])?);
        }
        Ok(exits)
    }

    /// Go's `compileVamSwitch`.
    fn compile_switch(
        &mut self,
        swtch: &dag::SwitchOp,
        parent: BoxPuller,
    ) -> Result<Vec<BoxPuller>> {
        let s = Switch::new(&self.rctx, parent);
        let mut exits = Vec::new();
        for c in &swtch.cases {
            let e = self
                .compile_expr_opt(&c.expr)
                .map_err(|e| e.prefixed("compiling switch case filter"))?;
            let route: BoxPuller = Box::new(s.add_case(e));
            exits.extend(self.compile_seq(&c.path, vec![route])?);
        }
        Ok(exits)
    }

    /// Go's `compileVamSortExprs`.
    fn compile_sort_exprs(&mut self, exprs: &[dag::SortExpr]) -> Result<Vec<SortExpr>> {
        exprs
            .iter()
            .map(|se| {
                let e = self.compile_expr_opt(&se.key)?;
                Ok(SortExpr::new(e, se.order, se.nulls))
            })
            .collect()
    }

    /// Go's `compileVamLeaf`.
    fn compile_leaf(
        &mut self,
        o: &dag::Op,
        parent: Option<BoxPuller>,
    ) -> Result<Option<BoxPuller>> {
        use dag::Op;
        if db::is_db_op(o) {
            let db = self.db()?;
            return db.compile_op(self, o, parent).map(Some);
        }
        let p: BoxPuller = match o {
            Op::AggregateOp(o) => self.compile_aggregate(o, need(parent)?)?,
            Op::CountOp(o) => {
                let e = match &o.expr {
                    Some(e) => Some(self.compile_expr(e)?),
                    None => None,
                };
                Box::new(Count::new(&self.rctx, need(parent)?, &o.alias, e))
            }
            Op::FileScan(o) => {
                let parent = parent.unwrap_or_else(null_puller);
                let pushdown = self.compile_pushdown(&o.pushdown)?;
                Box::new(FileScan::new(
                    &self.rctx,
                    self.env.clone(),
                    parent,
                    o.paths.clone(),
                    o.formats.clone(),
                    o.delim.clone(),
                    pushdown,
                ))
            }
            Op::HTTPScan(o) => {
                let headers = o.headers.as_ref();
                let plain = (o.method.is_empty() || o.method.eq_ignore_ascii_case("GET"))
                    && headers.is_none()
                    && o.body.is_empty();
                if plain {
                    // Go reads a plain GET like any other input, so the
                    // runtime reads what the compiler read to type it.
                    self.env.open(&self.rctx, &o.url, &o.format, &o.delim)?
                } else {
                    // Go's request body is a reader of the (possibly
                    // empty) string, which it sends as no body when empty.
                    self.env.open_http(
                        &self.rctx,
                        &o.url,
                        &o.format,
                        &o.delim,
                        &o.method,
                        headers,
                        Some(o.body.as_bytes()),
                        &crate::bsupio::Pushdown::default(),
                    )?
                }
            }
            Op::RobotScan(o) => self.compile_robot(o, parent)?,
            Op::FilterOp(o) => {
                let e = self.compile_expr_opt(&o.expr)?;
                Box::new(Filter::new(need(parent)?, e))
            }
            Op::FuseOp(o) => Box::new(crate::op::Fuse::new(&self.rctx, need(parent)?, o.complete)),
            Op::HeadOp(o) => Box::new(Head::new(need(parent)?, o.count)),
            Op::InferOp(o) => Box::new(crate::op::Infer::new(&self.rctx, need(parent)?, o.limit)),
            Op::MaterializedScan(o) => self.compile_materialized_scan(o.tag)?,
            Op::NullScan(_) => match parent {
                Some(parent) => Box::new(crate::op::NullScan::new(parent)),
                None => null_puller(),
            },
            Op::OutputOp(o) => match parent {
                None => return Ok(None),
                Some(parent) => Box::new(Output::new(
                    &self.rctx,
                    parent,
                    self.outputs.clone(),
                    &o.name,
                )),
            },
            Op::PassOp(_) => return Ok(parent),
            Op::PutOp(o) => {
                let putter = self.compile_put(o)?;
                Box::new(Values::new(need(parent)?, vec![putter]))
            }
            Op::DropOp(o) => {
                let dropper = self.compile_drop(o)?;
                Box::new(Values::new(need(parent)?, vec![dropper]))
            }
            Op::RenameOp(o) => {
                let renamer = self.compile_rename(o)?;
                Box::new(Values::new(need(parent)?, vec![renamer]))
            }
            Op::SortOp(o) => {
                let exprs = self.compile_sort_exprs(&o.exprs)?;
                Box::new(crate::op::Sort::new(
                    &self.rctx,
                    need(parent)?,
                    exprs,
                    o.reverse,
                ))
            }
            Op::TailOp(o) => Box::new(Tail::new(need(parent)?, o.count)),
            Op::SkipOp(o) => Box::new(crate::op::Skip::new(need(parent)?, o.count)),
            Op::UniqOp(o) => Box::new(crate::op::Uniq::new(&self.rctx, need(parent)?, o.cflag)),
            Op::DistinctOp(o) => {
                let e = self.compile_tuple_key(&o.expr, o.tuple)?;
                Box::new(crate::op::Distinct::new(&self.rctx, need(parent)?, e))
            }
            Op::DebugOp(o) => {
                let e = self.compile_expr_opt(&o.expr)?;
                // Go's compileVamExprWithEmpty: no filter, no evaluator.
                let filter = match &o.filter {
                    Some(f) => Some(self.compile_expr(f)?),
                    None => None,
                };
                Box::new(crate::op::Debug::new(
                    &self.rctx,
                    e,
                    filter,
                    self.outputs.clone(),
                    need(parent)?,
                ))
            }
            Op::UnnestOp(o) => {
                let e = self.compile_expr_opt(&o.expr)?;
                Box::new(Unnest::new(&self.rctx, need(parent)?, e, &o.field))
            }
            Op::TopOp(o) => {
                // The compiler allows only a positive limit.
                let limit = usize::try_from(o.limit)
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| Error::new("top: limit must be greater than 0"))?;
                let exprs = self.compile_sort_exprs(&o.exprs)?;
                Box::new(crate::op::Top::new(
                    &self.rctx,
                    need(parent)?,
                    limit,
                    exprs,
                    o.reverse,
                ))
            }
            Op::ValuesOp(o) => {
                let exprs = self.compile_exprs(&o.exprs)?;
                Box::new(Values::new(need(parent)?, exprs))
            }
            o => return Err(unsupported_error(&format!("DAG operator {}", o.kind()))),
        };
        Ok(Some(p))
    }

    /// Go's `RobotScan` case of `compileVamLeaf`.
    fn compile_robot(
        &mut self,
        o: &dag::RobotScan,
        parent: Option<BoxPuller>,
    ) -> Result<BoxPuller> {
        let e = self.compile_expr_opt(&o.expr)?;
        // Go's compiler never puts a filter in a robot scan (Go's rungen
        // would make it the scan's data filter).
        if o.filter.is_some() {
            return Err(unsupported_error("RobotScan with a filter"));
        }
        let mut opt = |e: &Option<dag::Expr>| -> Result<Option<BoxEval>> {
            e.as_ref().map(|e| self.compile_expr(e)).transpose()
        };
        let opts = crate::op::robot::HttpOpts {
            method: opt(&o.method)?,
            headers: opt(&o.headers)?,
            body: opt(&o.body)?,
        };
        let db = match &self.env.db {
            Some(_) => Some(self.db()?),
            None => None,
        };
        let pushdown = crate::bsupio::Pushdown {
            progress: self.progress().clone(),
            ..Default::default()
        };
        Ok(Box::new(crate::op::robot::Robot::new(
            &self.rctx,
            self.env.clone(),
            db,
            need(parent)?,
            e,
            o.format.clone(),
            o.delim.clone(),
            opts,
            pushdown,
        )))
    }

    fn compile_exprs(&mut self, exprs: &[dag::Expr]) -> Result<Vec<BoxEval>> {
        exprs.iter().map(|e| self.compile_expr(e)).collect()
    }

    /// Compiles `e`, which may be absent (Go's "null expression not
    /// allowed").
    pub fn compile_expr_opt(&mut self, e: &Option<dag::Expr>) -> Result<BoxEval> {
        match e {
            Some(e) => self.compile_expr(e),
            None => Err(Error::new("null expression not allowed")),
        }
    }

    /// Go's `compileVamExpr`.
    pub fn compile_expr(&mut self, e: &dag::Expr) -> Result<BoxEval> {
        use dag::Expr;
        // Expressions nest as deeply as the parser allows, and so do
        // their evaluators (see Grow).
        superdb_vector::stack::grow(|| {
            let evaluator = self.compile_expr_of(e)?;
            Ok(match e {
                Expr::BinaryExpr(_)
                | Expr::UnaryExpr(_)
                | Expr::CondExpr(_)
                | Expr::DotExpr(_)
                | Expr::RecordExpr(_)
                | Expr::CallExpr(_)
                | Expr::IndexExpr(_)
                | Expr::SliceExpr(_)
                | Expr::IsNullExpr(_)
                | Expr::ArrayExpr(_)
                | Expr::SetExpr(_)
                | Expr::MapExpr(_)
                | Expr::MapCallExpr(_)
                | Expr::SubqueryExpr(_)
                | Expr::RegexpMatchExpr(_)
                | Expr::RegexpSearchExpr(_)
                | Expr::StringMatchExpr(_)
                | Expr::SearchExpr(_)
                | Expr::SemiJoinExpr(_)
                | Expr::MatchExpr(_)
                | Expr::TypeAssertExpr(_) => Grow::boxed(evaluator),
                _ => evaluator,
            })
        })
    }

    fn compile_expr_of(&mut self, e: &dag::Expr) -> Result<BoxEval> {
        use dag::Expr;
        match e {
            Expr::ArrayExpr(ae) => {
                let elems = self.compile_list_elems(&ae.elems);
                let evaluator =
                    elems.map(|elems| -> BoxEval { Box::new(ArrayExpr::new(&self.rctx, elems)) });
                self.literal_if_const(e, evaluator)
            }
            Expr::SetExpr(se) => {
                let elems = self.compile_list_elems(&se.elems);
                let evaluator =
                    elems.map(|elems| -> BoxEval { Box::new(SetExpr::new(&self.rctx, elems)) });
                self.literal_if_const(e, evaluator)
            }
            Expr::MapExpr(me) => {
                let evaluator = self.compile_map_expr(me);
                self.literal_if_const(e, evaluator)
            }
            Expr::IndexExpr(e) => {
                let container = self.compile_expr_opt(&e.expr)?;
                let index = self.compile_expr_opt(&e.index)?;
                Ok(Box::new(Index::new(&self.rctx, container, index, e.base1)))
            }
            Expr::SliceExpr(e) => {
                let container = self.compile_expr_opt(&e.expr)?;
                let from = e.from.as_ref().map(|e| self.compile_expr(e)).transpose()?;
                let to = e.to.as_ref().map(|e| self.compile_expr(e)).transpose()?;
                Ok(Box::new(Slice::new(
                    &self.rctx, container, from, to, e.base1,
                )))
            }
            Expr::IsNullExpr(e) => {
                let operand = self.compile_expr_opt(&e.expr)?;
                Ok(Box::new(IsNull::new(operand)))
            }
            Expr::BinaryExpr(e) => self.compile_binary(e),
            Expr::CallExpr(e) => self.compile_call(e),
            Expr::MapCallExpr(e) => self.compile_map_call(e),
            Expr::DotExpr(e) => self.compile_dot_expr(e),
            Expr::PrimitiveExpr(e) => {
                let val = superdb::sup::parse_value(self.sctx(), &e.value)?;
                Ok(Box::new(Literal::new(self.sctx(), val)))
            }
            Expr::RecordExpr(re) => {
                let evaluator = self.compile_record_expr(re);
                self.literal_if_const(e, evaluator)
            }
            Expr::ThisExpr(e) => Ok(new_dotted_expr(&self.rctx, &e.chain)),
            Expr::TypeExpr(e) => {
                let typ = self.lookup_type(e.id)?;
                let val = superdb::Value::Type(typ);
                Ok(Box::new(Literal::new(self.sctx(), val)))
            }
            Expr::UnaryExpr(e) => self.compile_unary(e),
            Expr::CondExpr(e) => self.compile_conditional(e),
            Expr::SubqueryExpr(e) => self.compile_subquery(e),
            Expr::RegexpMatchExpr(e) => self.compile_regexp_match(e),
            Expr::RegexpSearchExpr(e) => self.compile_regexp_search(e),
            Expr::StringMatchExpr(e) => self.compile_string_match(e),
            Expr::SearchExpr(e) => self.compile_search(e),
            Expr::SemiJoinExpr(e) => Ok(Box::new(SemiJoin::new(
                self.db()?.resolve(),
                e.table,
                self.compile_expr_opt(&e.r#ref)?,
                self.compile_expr_opt(&e.pred)?,
                self.compile_expr_opt(&e.join)?,
            ))),
            Expr::MatchExpr(e) => self.compile_match_expr(e),
            Expr::TypeAssertExpr(e) => {
                let expr = self.compile_expr_opt(&e.expr)?;
                let typ = self.compile_expr_opt(&e.r#type)?;
                Ok(Box::new(TypeAssert::new(&self.rctx, expr, typ)))
            }
            // Go's runtime has no bad expression either, so this is its
            // error, not one for something unported (the semantic pass
            // evaluates one at compile time where Go does).
            dag::Expr::BadExpr(_) => Err(Error::new(
                "vector expression type *dag.BadExpr: not supported",
            )),
            e => Err(unsupported_error(&format!(
                "vector expression type {}",
                e.kind()
            ))),
        }
    }

    /// Go's `literalIfConst`: a constant expression is evaluated now and
    /// becomes a literal.
    fn literal_if_const(&mut self, e: &dag::Expr, evaluator: Result<BoxEval>) -> Result<BoxEval> {
        let mut evaluator = evaluator?;
        if !is_const(e) {
            return Ok(evaluator);
        }
        let val = self.eval_at_compile_time(&mut evaluator)?;
        Ok(Box::new(Literal::new(self.sctx(), val)))
    }

    /// Go's `evalEvaluatorAtCompileTime`.  Go recovers from a panic here
    /// and returns an error value; a panic in this runtime is a bug, so it
    /// isn't caught.
    fn eval_at_compile_time(&mut self, e: &mut BoxEval) -> Result<superdb::Value> {
        let this: Any = ErrorVec::new_string(self.sctx(), "evalAtCompileTime", 1).into();
        let vec = e.eval(&this);
        if vec.len() != 1 {
            return Err(Error::new(format!(
                "internal error: constant expression has {} values",
                vec.len()
            )));
        }
        Ok(to_values(&vec)?.remove(0))
    }

    /// Go's `evalAtCompileTime`: the value of `e`, a constant expression
    /// (null if it's absent).
    pub fn eval_at_compile_time_expr(&mut self, e: Option<&dag::Expr>) -> Result<superdb::Value> {
        let Some(e) = e else {
            return Ok(superdb::Value::Null);
        };
        let mut e = self.compile_expr(e)?;
        self.eval_at_compile_time(&mut e)
    }

    /// Go's `compilePushdown`, for the BSUP reader: the projection, with
    /// the types of its assertions resolved in the query's type context,
    /// the filters, the environment's number of concurrent readers, and
    /// the query's meter.
    pub fn compile_pushdown(
        &mut self,
        p: &superdb_dag::op::Pushdown,
    ) -> Result<crate::bsupio::Pushdown> {
        use std::sync::{Arc, Mutex};
        use superdb_vector::projection::{AssertPath, Projection, TypeNeed};
        let type_need = |need| match need {
            superdb_dag::TypeNeed::Shallow => TypeNeed::Shallow,
            superdb_dag::TypeNeed::Tags => TypeNeed::Tags,
            superdb_dag::TypeNeed::Deep => TypeNeed::Deep,
        };
        let mut asserts = Vec::with_capacity(p.assert_projection.len());
        for a in &p.assert_projection {
            asserts.push(AssertPath {
                parent: a.parent,
                path: a.path.clone(),
                type_id: self.lookup_type(a.type_id)?.type_id(),
                has_projection: a.has_projection,
                projection: a.projection.clone(),
                type_projection: a.type_projection.clone(),
            });
        }
        let mut projection = Projection::maybe(
            p.has_projection,
            &p.projection,
            &p.type_projection,
            Projection::unflatten_asserts(&asserts),
        );
        for t in &p.type_paths {
            projection = projection.insert_type_need(&t.path, type_need(t.need));
        }
        for g in &p.guard_projection {
            projection = projection.insert_guard(&g.path, g.non_record, g.has.clone());
        }
        let filter_projection = |f: &superdb_dag::op::ScanFilter| {
            let mut projection = Projection::maybe(
                f.has_projection,
                &f.projection,
                &f.type_projection,
                Projection::all(),
            );
            for t in &f.type_paths {
                projection = projection.insert_type_need(&t.path, type_need(t.need));
            }
            projection
        };
        // Go's concurrent pullers each compile the filter; here each of
        // the readers' threads may evaluate one at once.
        let readers = self.env.reader_opts.concurrent_readers.max(1);
        let data_filter = match &p.data_filter {
            Some(df) => Some(crate::bsupio::DataFilter::new(
                filter_projection(df),
                (0..readers)
                    .map(|_| self.compile_expr_opt(&df.expr))
                    .collect::<Result<_>>()?,
            )),
            None => None,
        };
        let meta_filter = match &p.meta_filter {
            Some(mf) => {
                let expr = self.compile_expr_opt(&mf.expr)?;
                Some(crate::bsupio::MetaFilter {
                    projection: filter_projection(mf),
                    not_expr: Arc::new(Mutex::new(Box::new(crate::expr::logic::Not::new(
                        &self.rctx, expr,
                    )))),
                    // The meta filter is the pruner's of the data filter.
                    in_paths: p
                        .data_filter
                        .as_ref()
                        .and_then(|df| df.expr.as_ref())
                        .and_then(in_container_paths),
                })
            }
            None => None,
        };
        let search_filter = match p.search_filter.as_ref().and_then(|sf| sf.expr.as_ref()) {
            Some(e) => search::compile_search(self.sctx(), e)?.map(Arc::new),
            None => None,
        };
        Ok(crate::bsupio::Pushdown {
            projection,
            data_filter,
            concurrent_readers: readers,
            unordered: p.unordered,
            meta_filter,
            search_filter,
            progress: self.progress.clone(),
        })
    }

    /// Go's `lookupType`.
    fn lookup_type(&mut self, id: i64) -> Result<superdb::Type> {
        if let Some(p) = u32::try_from(id).ok().and_then(superdb::Primitive::from_id) {
            return Ok(superdb::Type::Primitive(p));
        }
        let Some(mapper) = &mut self.mapper else {
            return Err(Error::new(format!(
                "internal error: type ID {id} not resolved due to missing types table"
            )));
        };
        u32::try_from(id)
            .ok()
            .and_then(|id| mapper.lookup_type(id))
            .ok_or_else(|| {
                // A type too deep for the mapper (as BSUP's reader says).
                if mapper.too_deep() {
                    return Error::new(format!(
                        "type nested more than {} deep",
                        superdb::MAX_FUSED_TYPE_DEPTH
                    ));
                }
                Error::new(format!(
                    "internal error: type ID {id} not found in types table"
                ))
            })
    }

    /// The first part of Go's `compileTableArgs` for the call `f`
    /// (get or put): its table, ref and commit arguments, which must be
    /// strings known at compile time.
    pub fn table_arg_strings(&mut self, f: &str, call: &dag::CallExpr) -> Result<[String; 3]> {
        if call.args.len() != 4 {
            return Err(Error::new(format!(
                "internal error: {f} requires table, ref, commit, and value arguments"
            )));
        }
        let mut vals: [String; 3] = Default::default();
        for (val, arg) in vals.iter_mut().zip(&call.args) {
            match &self.eval_at_compile_time_expr(Some(arg))? {
                superdb::Value::String(s) => *val = s.clone(),
                _ => {
                    return Err(Error::new(format!(
                        "internal error: {f} table arguments must be strings"
                    )));
                }
            }
        }
        Ok(vals)
    }

    /// Go's `compileVamCall`.
    fn compile_call(&mut self, call: &dag::CallExpr) -> Result<BoxEval> {
        let is_udf = self.defs.is_func(&call.tag);
        if !is_udf && matches!(call.tag.as_str(), "deref" | "resolve") && self.env.db.is_none() {
            let [arg] = call.args.as_slice() else {
                return Err(Error::new(format!(
                    "internal error: {} requires one argument",
                    call.tag
                )));
            };
            let arg = self.compile_expr(arg)?;
            let resolve = Arc::new(crate::expr::deref::NoDatabase);
            if call.tag == "resolve" {
                return Ok(Box::new(crate::expr::resolve::ResolveRefs::new(
                    &self.rctx, resolve, arg,
                )));
            }
            return Ok(Box::new(crate::expr::deref::Deref::new(
                &self.rctx, resolve, arg,
            )));
        }
        if !is_udf && matches!(call.tag.as_str(), "get" | "put") && self.env.db.is_none() {
            // Go checks the table arguments before it finds no database.
            self.table_arg_strings(&call.tag, call)?;
            return Err(no_database());
        }
        if !is_udf && matches!(call.tag.as_str(), "get" | "put" | "deref" | "resolve") {
            let db = self.db()?;
            return db.compile_call(self, call);
        }
        let func: Box<dyn function::Function> = if is_udf {
            Box::new(self.compile_udf(&call.tag)?)
        } else {
            function::new(&self.rctx, &call.tag, call.args.len())
                .map_err(|e| e.prefixed(&call.tag))?
        };
        let mut exprs = call
            .args
            .iter()
            .map(|e| self.compile_expr(e))
            .collect::<Result<Vec<_>>>()?;
        if call.tag == "cast"
            && exprs.len() == 2
            && let Some(typ) = exprs[1].literal().cloned()
        {
            let e = exprs.remove(0);
            match function::cast::new_literal_cast(&self.rctx, e, &typ) {
                Ok(cast) => return Ok(cast),
                Err(e) => exprs.insert(0, e),
            }
        }
        // A function that takes no arguments takes this, which gives the
        // length of its result.
        if func.needs_input() || exprs.is_empty() {
            exprs.insert(0, new_dotted_expr(&self.rctx, &Vec::new()));
        }
        Ok(Box::new(Call::new(&self.rctx, func, exprs)))
    }

    /// Go's `compileVamBinary`.
    fn compile_binary(&mut self, e: &dag::BinaryExpr) -> Result<BoxEval> {
        let lhs = self.compile_expr_opt(&e.lhs)?;
        let rhs = self.compile_expr_opt(&e.rhs)?;
        match e.op.as_str() {
            "and" => Ok(Box::new(And::new(&self.rctx, lhs, rhs))),
            "or" => Ok(Box::new(Or::new(&self.rctx, lhs, rhs))),
            "==" | "!=" | "<" | "<=" | ">" | ">=" => {
                Ok(Box::new(Compare::new(&self.rctx, &e.op, lhs, rhs)))
            }
            "in" => Ok(Box::new(In::new(&self.rctx, lhs, rhs))),
            "+" | "-" | "*" | "/" | "%" => Ok(Box::new(Arith::new(&self.rctx, &e.op, lhs, rhs))),
            "??" => Ok(Box::new(Noneish::new(lhs, rhs))),
            op => Err(Error::new(format!("invalid binary operator {op}"))),
        }
    }

    /// Go's `compileVamConditional`.
    fn compile_conditional(&mut self, e: &dag::CondExpr) -> Result<BoxEval> {
        let predicate = self.compile_expr_opt(&e.cond)?;
        let then_expr = self.compile_expr_opt(&e.then)?;
        let else_expr = self.compile_expr_opt(&e.r#else)?;
        Ok(Box::new(Conditional::new(
            &self.rctx, predicate, then_expr, else_expr,
        )))
    }

    /// Go's `compileVamUnary`.
    fn compile_unary(&mut self, e: &dag::UnaryExpr) -> Result<BoxEval> {
        let operand = self.compile_expr_opt(&e.operand)?;
        match e.op.as_str() {
            "!" => Ok(Box::new(Not::new(&self.rctx, operand))),
            "-" => Ok(Box::new(UnaryMinus::new(&self.rctx, operand))),
            op => Err(Error::new(format!("unknown unary operator {op}"))),
        }
    }

    /// Go's `compileVamDotExpr`.
    fn compile_dot_expr(&mut self, dot: &dag::DotExpr) -> Result<BoxEval> {
        let record = self.compile_expr_opt(&dot.lhs)?;
        Ok(Box::new(DotExpr::new(
            &self.rctx,
            DotEntity::Other(record),
            &dot.rhs,
            dot.noneish,
            dot.nullish,
        )))
    }

    /// Go's `compileVamListElems`.
    fn compile_list_elems(&mut self, elems: &[dag::VectorElem]) -> Result<Vec<ListElem>> {
        elems
            .iter()
            .map(|elem| {
                Ok(match elem {
                    dag::VectorElem::Spread(s) => ListElem::Spread(self.compile_expr_opt(&s.expr)?),
                    dag::VectorElem::VectorValue(v) => {
                        ListElem::Value(self.compile_expr_opt(&v.expr)?)
                    }
                })
            })
            .collect()
    }

    /// Go's `compileVamMapExpr`.
    fn compile_map_expr(&mut self, m: &dag::MapExpr) -> Result<BoxEval> {
        let mut entries = Vec::with_capacity(m.entries.len());
        for entry in &m.entries {
            let key = self.compile_expr_opt(&entry.key)?;
            let val = self.compile_expr_opt(&entry.value)?;
            entries.push(Entry { key, val });
        }
        Ok(Box::new(MapExpr::new(&self.rctx, entries)))
    }

    /// Go's `compileVamRecordExpr` (`compileVamRecordExprOf` without put).
    fn compile_record_expr(&mut self, e: &dag::RecordExpr) -> Result<BoxEval> {
        self.compile_record_expr_of(e, false)
    }
}

/// Go's `Value.IsError`.
fn is_error_value(v: &superdb::Value) -> bool {
    use superdb::Value;
    let mut v = v;
    loop {
        v = match v {
            Value::Named(_, x) | Value::Ref(_, x) => x,
            Value::Error(_) | Value::Missing => return true,
            _ => return false,
        }
    }
}

/// The two parents of a join (Go's `ErrJoinParents` if there aren't two).
fn join_parents(parents: Vec<BoxPuller>) -> Result<(BoxPuller, BoxPuller)> {
    let Ok([left, right]) = <[BoxPuller; 2]>::try_from(parents) else {
        return Err(Error::new(
            "join requires two upstream parallel query paths",
        ));
    };
    Ok((left, right))
}

/// Go's `vio.NewPuller(vector.NewNull(1))`.
fn null_puller() -> BoxPuller {
    Box::new(VecPuller::new(vec![Null::new(1).into()]))
}

/// Returns the parent of an operator that must have one.  (Go passes a
/// nil parent along and the operator crashes when it pulls it.)
fn need(parent: Option<BoxPuller>) -> Result<BoxPuller> {
    parent.ok_or_else(|| Error::new("internal error: operator has no parent"))
}

/// Go's `isEntry`.  It recurses through forks, which nest as deeply as
/// the parser allows.
fn is_entry(seq: &dag::Seq, scan_is_entry: bool) -> bool {
    use dag::Op;
    superdb_vector::stack::grow(|| match seq.first() {
        None => false,
        Some(
            Op::ListerScan(_)
            | Op::HTTPScan(_)
            | Op::TableScan(_)
            | Op::DBMetaScan(_)
            | Op::TableMetaScan(_)
            | Op::CommitMetaScan(_)
            | Op::MaterializedScan(_),
        ) => true,
        // In a fork, a file scan runs once per value of its input, and a
        // null scan once per stream.
        Some(Op::FileScan(_) | Op::NullScan(_)) => scan_is_entry,
        Some(Op::ForkOp(f)) => {
            !f.paths.is_empty() && f.paths.iter().all(|s| is_entry(s, scan_is_entry))
        }
        _ => false,
    })
}

/// Go's `dag.IsConst`.
fn is_const(e: &dag::Expr) -> bool {
    use dag::Expr;
    superdb_vector::stack::grow(|| match e {
        Expr::PrimitiveExpr(_) => true,
        Expr::RecordExpr(e) => e.elems.iter().all(|elem| match elem {
            dag::RecordElem::Field(f) => f.value.as_ref().is_some_and(is_const),
            dag::RecordElem::Spread(_) => false,
        }),
        Expr::ArrayExpr(e) => is_const_vector_elems(&e.elems),
        Expr::SetExpr(e) => is_const_vector_elems(&e.elems),
        Expr::MapExpr(e) => e.entries.iter().all(|entry| {
            entry.key.as_ref().is_some_and(is_const) && entry.value.as_ref().is_some_and(is_const)
        }),
        _ => false,
    })
}

fn is_const_vector_elems(elems: &[dag::VectorElem]) -> bool {
    elems.iter().all(|elem| match elem {
        dag::VectorElem::VectorValue(v) => v.expr.as_ref().is_some_and(is_const),
        dag::VectorElem::Spread(_) => false,
    })
}

/// The paths of the values `e` compares with a container literal by `in`
/// (`x in [1,2]` is true of `[1,2]`), or `None` if `e` can't be read.
/// The DAG is read as its marshaled value, whose `in`s are binary
/// expressions of op "in", so no expression is missed.
fn in_container_paths(e: &superdb_dag::Expr) -> Option<Vec<Vec<String>>> {
    use superdb::Value;
    fn kind(v: &Value) -> Option<&str> {
        match v.field("kind") {
            Some(Value::String(k)) => Some(k),
            _ => None,
        }
    }
    fn walk(v: &Value, out: &mut Vec<Vec<String>>) -> Option<()> {
        match v {
            Value::Record(fields) => {
                if kind(v) == Some("BinaryExpr")
                    && matches!(v.field("op"), Some(Value::String(op)) if op == "in")
                    && let (Some(lhs), Some(rhs)) = (v.field("lhs"), v.field("rhs"))
                    && kind(lhs) == Some("ThisExpr")
                    && matches!(
                        kind(rhs),
                        Some("ArrayExpr" | "SetExpr" | "RecordExpr" | "MapExpr")
                    )
                {
                    let Some(Value::Array(_, chain)) = lhs.field("chain") else {
                        return None;
                    };
                    let mut path = Vec::new();
                    // Each element of the chain is a field, {ID:name,...}.
                    for c in chain {
                        let Some(Value::String(s)) = c.field("ID") else {
                            return None;
                        };
                        path.push(s.clone());
                    }
                    out.push(path);
                }
                for (_, f) in fields {
                    walk(f, out)?;
                }
            }
            Value::Array(_, vs) | Value::Set(_, vs) => {
                for x in vs {
                    walk(x, out)?;
                }
            }
            Value::Union(_, x) | Value::Named(_, x) => walk(x, out)?,
            _ => {}
        }
        Some(())
    }
    let v = superdb_dag::marshal::marshal(e).ok()?;
    let mut out = Vec::new();
    walk(&v, &mut out)?;
    Some(out)
}

/// Go's `EvalAtCompileTimeWithEnv`: the value of `main`'s expression,
/// with its types in `sctx`, evaluated on an error value as `this`.  A
/// subquery of the expression reads its data through `env` (Go's
/// `EvalAtCompileTime` passes no environment, which a constant expression
/// never reads).  The values of output and debug operators are discarded.
/// An expression that needs a part of the runtime that isn't ported
/// fails with that error rather than evaluating to a value that merely
/// looks right.
pub fn eval_at_compile_time(
    sctx: &superdb::Context,
    env: Arc<Environment>,
    main: &dag::MainExpr,
) -> Result<superdb::Value> {
    let rctx = Context::new(sctx.clone());
    let mut b = Builder::new(&rctx, env, Arc::new(Outputs::new()));
    b.outputs = None;
    b.init(&main.types, &main.funcs, &main.materialized_defs)?;
    // The builder holds the query's state (its functions' bodies and
    // materialized queries) while the expression is evaluated.
    let val = b.eval_at_compile_time_expr(main.expr.as_ref());
    rctx.check_unsupported()?;
    val
}

/// Go's `EvalOn`: evaluates `e` on `this`, as at run time, so the
/// optimizer can learn what `e` does for particular values.  `types` holds
/// the named types `e` may refer to (see `dag::Main`), and `e` must not
/// call a user-defined function or read data.  It fails if `e` can't be
/// compiled or needs a part of the runtime that isn't ported.  (Go also
/// fails if evaluating `e` panics.)
pub fn eval_on(
    sctx: &superdb::Context,
    types: &dag::TypeDefs,
    e: &dag::Expr,
    this: &superdb_vector::Any,
) -> Result<superdb_vector::Any> {
    let rctx = Context::new(sctx.clone());
    let mut b = Builder::new(&rctx, Arc::default(), Arc::new(Outputs::new()));
    b.outputs = None;
    b.init(types, &[], &[])?;
    let mut evaluator = b.compile_expr(e)?;
    let vec = evaluator.eval(this);
    rctx.check_unsupported()?;
    Ok(vec)
}

#[cfg(test)]
mod tests {
    use superdb_compiler::{compiler, parser};
    use superdb_dag::Op;

    /// The `in_container_paths` of the data filter of the scan of
    /// `query`'s optimized DAG.
    fn paths(query: &str) -> Option<Vec<Vec<String>>> {
        let ast = parser::parse_text(query).unwrap();
        let env = compiler::Environment {
            dynamic: true,
            ..Default::default()
        };
        let mut main = compiler::analyze(&ast, &env, false).unwrap();
        compiler::optimize(&mut main, &env, 0).unwrap();
        let Op::FileScan(scan) = &main.body[0] else {
            panic!("{:?}", main.body[0]);
        };
        let df = scan.pushdown.data_filter.as_ref().unwrap();
        super::in_container_paths(df.expr.as_ref().unwrap())
    }

    #[test]
    fn in_container_paths_of_filters() {
        let p = |names: &[&[&str]]| -> Option<Vec<Vec<String>>> {
            Some(
                names
                    .iter()
                    .map(|n| n.iter().map(|s| s.to_string()).collect())
                    .collect(),
            )
        };
        assert_eq!(paths("from 'f.bsup' | where x == 1"), p(&[]));
        assert_eq!(paths("from 'f.bsup' | where x in [1,2]"), p(&[&["x"]]));
        assert_eq!(
            paths("from 'f.bsup' | where x == 1 or (y.z in {a:1} and w in set[3])"),
            p(&[&["y", "z"], &["w"]])
        );
        assert_eq!(
            paths("from 'f.bsup' | search x in [1] and 'k'"),
            p(&[&["x"]])
        );
    }
}
