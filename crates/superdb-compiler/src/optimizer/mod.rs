//! The optimizer.
//!
//! Go: `compiler/optimizer`.  One Rust file per Go file:
//!
//! | Module               | Go source                          |
//! |----------------------|------------------------------------|
//! | `mod.rs`             | `optimizer.go`                     |
//! | `deadfields`         | `deadfields.go`                    |
//! | `demand`             | `demand/demand.go`                 |
//! | `demand_analysis`    | `demand.go`                        |
//! | `join`               | `join.go`                          |
//! | `op`                 | `op.go`                            |
//! | `outerjoin`          | `outerjoin.go`                     |
//! | `parallelize`        | `parallelize.go`                   |
//! | `projection`         | `projection.go`                    |
//! | `pruner`             | `pruner.go`                        |
//! | `stringmatch`        | `stringmatch.go`                   |
//! | `vam`                | `vam.go`                           |
//! | `walk`               | `walkT` and `dag.WalkT`            |
//! | `projection_tree`    | what's used of `pkg/field`'s projections |
//! | `sortkey`            | `order.SortKey(s)`                 |
//!
//! Go's DAG shares nodes by pointer here and there and copies them with
//! `CopyOp`/`CopyExpr`; here nodes are values, cloned where Go copies or
//! shares them.  Go's passes don't change a shared node in a way that
//! makes this differ.

use std::collections::{HashMap, VecDeque};

use superdb_dag as dag;
use superdb_dag::{
    BinaryExpr, CallExpr, Chain, ChainElem, DotExpr, Expr, FilterOp, ListerScan, Op, OutputOp,
    PassOp, PrimitiveExpr, RecordElem, Seq, ThisExpr, TopOp, Uuid,
};
use superdb_runtime::expr::function::is_volatile;

use crate::compiler::Environment;
use crate::semantic::grow;

mod deadfields;
pub mod demand;
mod demand_analysis;
mod join;
mod op;
mod outerjoin;
mod parallelize;
mod projection;
mod projection_tree;
mod pruner;
pub mod sortkey;
mod stringmatch;
mod vam;
mod walk;

pub use demand_analysis::demand_for_seq;
pub use op::fields_of;
pub use vam::is_count_by_string;

use demand_analysis::{DemandTable, analyze_demand};

/// The number of operators in `main`, counting those within others (e.g.,
/// a fork's branches and subqueries) and those of its functions.
pub fn count_ops(main: &mut dag::Main) -> usize {
    let mut n = 0;
    walk::walk_main(main, &mut walk::OpFn(|_: &mut dag::Op| n += 1));
    n
}
use sortkey::SortKeys;
use walk::{ExprFn, SeqFn, walk_expr, walk_op_fields, walk_ops, walk_seq};

pub struct Optimizer<'a> {
    env: &'a Environment,
    /// The number of entry points (sources) seen, for parallelizing.
    nent: usize,
    /// The named types of the DAG being optimized (see `dag::Main`).
    types: dag::TypeDefs,
    /// The volatile user-defined functions of the DAG being optimized.
    volatile: deadfields::Volatile,
}

impl<'a> Optimizer<'a> {
    pub fn new(env: &'a Environment) -> Optimizer<'a> {
        Optimizer {
            env,
            nent: 0,
            types: Default::default(),
            volatile: Default::default(),
        }
    }

    /// Transforms the DAG by attempting to lift stateless operators from the
    /// downstream sequence into the trunk of each data source in the From
    /// operator at the entry point of the DAG.  Once these paths are lifted,
    /// it also attempts to move any candidate filtering operations into the
    /// source's pushdown predicate.  This should be called before
    /// [`Optimizer::parallelize`].
    pub fn optimize(&mut self, main: &mut dag::Main) -> Result<(), String> {
        self.types = main.types.clone();
        self.volatile = deadfields::Volatile::new(&main.funcs);
        stringmatch::rewrite_string_matches(main);
        for m in main.materialized_defs.iter_mut() {
            let body = std::mem::take(&mut m.body);
            m.body = self.optimize_seq(body)?;
        }
        let body = std::mem::take(&mut main.body);
        main.body = self.optimize_seq(body)?;
        Ok(())
    }

    fn optimize_seq(&mut self, seq: Seq) -> Result<Seq, String> {
        let seq = lift_filter_ops(seq, &self.volatile);
        let seq = merge_filters(seq);
        let mut seq = merge_values_ops(seq, &self.volatile);
        inline_record_expr_spreads(&mut seq);
        outerjoin::convert_outer_joins(&mut seq);
        let mut seq = join::lift_filters_into_joins(seq);
        join::replace_join_with_hash_join(&mut seq);
        let seq = self.join_filter_pullup(seq, true);
        let seq = remove_pass_ops(seq);
        let mut seq = replace_sort_and_head_or_tail_with_top(seq);
        self.optimize_parallels(&mut seq);
        let seq = merge_filters(seq);
        let seq = self.optimize_source_paths(seq)?;
        let mut seq = remove_pass_ops(seq);
        let mut table = analyze_demand(&seq);
        while deadfields::remove_dead_fields(&mut seq, &table, &self.volatile) {
            table = analyze_demand(&seq);
        }
        self.add_sort_key_demand(&mut seq, &mut table)?;
        projection::set_projections(&mut seq, &table);
        set_pushdown_unordered(&mut seq, false);
        Ok(seq)
    }

    /// Adds the table's sort keys to the demand for each SeqScan preceded
    /// by a SlicerOp since the scan merges the overlapping objects of each
    /// slice by the sort keys.
    fn add_sort_key_demand(&self, seq: &mut Seq, table: &mut DemandTable) -> Result<(), String> {
        let mut err = None;
        walk_seq(
            seq,
            &mut SeqFn(|seq: &mut Seq| {
                if err.is_some() {
                    return;
                }
                for k in 1..seq.len() {
                    let Op::SeqScan(scan) = &seq[k] else {
                        continue;
                    };
                    if !matches!(seq[k - 1], Op::SlicerOp(_)) {
                        continue;
                    }
                    let sort_keys = match self.sort_key(&scan.table) {
                        Ok(keys) => keys,
                        Err(e) => {
                            err = Some(e);
                            return;
                        }
                    };
                    let Some(d) = table.get(&seq[k]) else {
                        continue;
                    };
                    let mut d = d.clone();
                    for key in &sort_keys {
                        let e = new_this_path(&key.path);
                        d = demand::union2(d, demand_analysis::demand_for_expr(Some(&e)));
                    }
                    table.set(&seq[k], d);
                }
            }),
        );
        err.map_or(Ok(()), Err)
    }

    /// Go's `OptimizeDeleter`.
    pub fn optimize_deleter(
        &mut self,
        main: &mut dag::Main,
        replicas: usize,
    ) -> Result<(), String> {
        const BAD: &str = "internal error: bad deleter structure";
        let [
            Op::DeleteScan(scan),
            Op::FilterOp(filter),
            Op::OutputOp(output),
        ] = main.body.as_slice()
        else {
            return Err(BAD.into());
        };
        let lister = ListerScan {
            table: scan.id,
            commit: scan.commit,
            key_pruner: None,
        };
        let sort_keys = self.sort_key(&lister.table)?;
        let deleter: Op = dag::DeleterScan {
            table: scan.id,
            r#where: filter.expr.clone(),
            //XXX KeyPruner?
            key_pruner: None,
        }
        .into();
        let lister = ListerScan {
            key_pruner: pruner::maybe_new_range_pruner(filter.expr.as_ref(), &sort_keys),
            ..lister
        };
        let scatter = dag::ScatterOp {
            paths: (0..replicas).map(|_| vec![deleter.clone()]).collect(),
        };
        let merge: Op = match sortkey::primary(&sort_keys) {
            None => dag::CombineOp {}.into(),
            Some(key) => dag::MergeOp {
                exprs: vec![dag::SortExpr {
                    key: Some(new_this_path(&key.path)),
                    order: key.order,
                    nulls: sortkey::nulls_max(key.order, true),
                }],
            }
            .into(),
        };
        let output: Op = Op::OutputOp(output.clone());
        main.body = vec![lister.into(), scatter.into(), merge, output];
        Ok(())
    }

    fn optimize_source_paths(&mut self, mut seq: Seq) -> Result<Seq, String> {
        let mut err = None;
        walk_seq(
            &mut seq,
            &mut SeqFn(|seq: &mut Seq| {
                if err.is_some() {
                    return;
                }
                if let Err(e) = self.optimize_source_path(seq) {
                    err = Some(e);
                }
            }),
        );
        err.map_or(Ok(seq), Err)
    }

    fn optimize_source_path(&mut self, seq: &mut Seq) -> Result<(), String> {
        if seq.is_empty() {
            return Err("internal error: optimizer encountered empty sequential operator".into());
        }
        if seq.len() == 1 {
            // Nothing to push down.
            return Ok(());
        }
        if matches!(seq[..2], [Op::NullScan(_), Op::FileScan(_)]) {
            // The null scan only makes the file scan run once.
            let mut scan = seq.split_off(1);
            let res = self.optimize_source_path(&mut scan);
            seq.append(&mut scan);
            return res;
        }
        // Go ignores the result (and the error).
        let _ = self.propagate_sort_key(seq, &[Vec::new()]);
        // See if we can lift a filtering predicate into the source op.
        // The filter might be nil in which case we just put the chain back
        // on the source op and zero out the source's filter.
        let filter = match &seq[1] {
            Op::FilterOp(f) => Some(f.expr.clone()),
            _ => None,
        };
        let chain_start = if filter.is_some() { 2 } else { 1 };
        let filter = filter.flatten();
        match &mut seq[0] {
            Op::TableScan(op) => {
                self.nent += 1;
                // Here we transform a TableScan into a Lister followed by
                // one or more chains of slicers and sequence scanners.
                let (id, commit) = (op.id, op.commit);
                // Check to see if we can add a range pruner when the sort
                // key is used in a normal filtering operation.
                let sort_keys = self.sort_key(&id)?;
                let key_pruner = pruner::maybe_new_range_pruner(filter.as_ref(), &sort_keys);
                let chain: Seq = seq.split_off(chain_start);
                let (_, _, order_required) = self.concurrent_path(&chain, &sort_keys)?;
                let mut out: Seq = vec![
                    ListerScan {
                        table: id,
                        commit,
                        key_pruner: key_pruner.clone(),
                    }
                    .into(),
                ];
                if order_required {
                    out.push(dag::SlicerOp {}.into());
                }
                let mut scan = dag::SeqScan {
                    table: id,
                    commit,
                    pushdown: empty_pushdown(),
                    key_pruner,
                };
                if let Some(filter) = &filter {
                    // Table objects are BSUP so the reader applies the
                    // filter.  The demand pass comes subsequently and will
                    // add the projections.
                    scan.pushdown.data_filter = Some(scan_filter(filter.clone()));
                    scan.pushdown.meta_filter = pruner::new_meta_filter(filter);
                }
                out.push(scan.into());
                out.extend(chain);
                *seq = out;
            }
            Op::FileScan(op) => {
                self.nent += 1;
                if let Some(filter) = &filter {
                    // Here, we install the filter without a projection.
                    // The demand pass comes subsequently and will add the
                    // projection.
                    op.pushdown.data_filter = Some(scan_filter(filter.clone()));
                    op.pushdown.meta_filter = pruner::new_meta_filter(filter);
                    if op.formats.iter().all(|f| f == "bsup") {
                        // We only have BSUP and the BSUP reader applies the
                        // filter so drop the FilterOp.
                        seq.remove(1);
                    }
                }
            }
            Op::CommitMetaScan(op) => {
                self.nent += 1;
                if op.tap {
                    let sort_keys = self.sort_keys_of_source(&seq[0])?;
                    let Op::CommitMetaScan(op) = &mut seq[0] else {
                        unreachable!()
                    };
                    // Check to see if we can add a range pruner when the
                    // sort key is used in a normal filtering operation.
                    op.key_pruner = pruner::maybe_new_range_pruner(filter.as_ref(), &sort_keys);
                    // Delete the downstream operators when we are tapping
                    // the object list.
                    let output = match seq.last() {
                        Some(Op::OutputOp(o)) => Op::OutputOp(o.clone()),
                        _ => OutputOp {
                            name: "main".into(),
                        }
                        .into(),
                    };
                    seq.truncate(1);
                    seq.push(output);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Go's `SortKeys`: the sort keys at the output of `seq`.
    pub fn sort_keys(&self, seq: &Seq) -> Result<Vec<SortKeys>, String> {
        self.propagate_sort_key(seq, &[Vec::new()])
    }

    /// Analyzes `seq` and attempts to push the scan order of the data
    /// source into the first downstream aggregation.  (We could continue the
    /// analysis past that point but don't bother yet because we do not yet
    /// support any optimization past the first aggregation.)  For parallel
    /// paths, we propagate the scan order if it's the same at egress of all
    /// of the paths.
    fn propagate_sort_key(
        &self,
        seq: &[Op],
        parents: &[SortKeys],
    ) -> Result<Vec<SortKeys>, String> {
        let mut out = Vec::new();
        self.propagate_sort_key_into(seq, parents, &mut out)?;
        Ok(out)
    }

    /// Go's `propagateSortKey`, pushing the sort keys at the output of
    /// `seq` to `sink`.  Go returns them as a slice, and each fork appends
    /// the slices of its paths, which is quadratic in nested forks.  Here
    /// the keys stream to the end of the outermost seq, and each op in a
    /// seq but the last streams them to a [`Condense`], since an op only
    /// looks at its parents condensed to one.
    fn propagate_sort_key_into(
        &self,
        seq: &[Op],
        parents: &[SortKeys],
        sink: &mut dyn KeySink,
    ) -> Result<(), String> {
        let Some((last, init)) = seq.split_last() else {
            for p in parents {
                sink.push(p.clone());
            }
            return Ok(());
        };
        let mut parent = condense(parents);
        for op in init {
            let mut c = Condense::default();
            self.propagate_sort_key_op_into(op, &parent, &mut c)?;
            parent = c.finish();
        }
        self.propagate_sort_key_op_into(last, &parent, sink)
    }

    fn propagate_sort_key_op(
        &self,
        op: &Op,
        parents: &[SortKeys],
    ) -> Result<Vec<SortKeys>, String> {
        let mut out = Vec::new();
        self.propagate_sort_key_op_into(op, &condense(parents), &mut out)?;
        Ok(out)
    }

    /// Go's `propagateSortKeyOp` given its parents condensed to `parent`
    /// (see [`condense`]), pushing the keys to `sink`.
    fn propagate_sort_key_op_into(
        &self,
        op: &Op,
        parent: &SortKeys,
        sink: &mut dyn KeySink,
    ) -> Result<(), String> {
        grow(|| {
            match op {
                Op::HashJoinOp(_) | Op::JoinOp(_) | Op::AggregateOp(_) => sink.push(Vec::new()),
                Op::ForkOp(_) | Op::ScatterOp(_) => {
                    let paths = match op {
                        Op::ForkOp(o) => &o.paths,
                        Op::ScatterOp(o) => &o.paths,
                        _ => unreachable!(),
                    };
                    for seq in paths {
                        self.propagate_sort_key_into(seq, std::slice::from_ref(parent), sink)?;
                    }
                }
                Op::MergeOp(o) => {
                    let mut keys = op::sort_keys_of_sort_exprs(&o.exprs);
                    if keys.len() != o.exprs.len() || keys != *parent {
                        keys = Vec::new();
                    }
                    sink.push(keys)
                }
                Op::TableScan(_) | Op::ListerScan(_) | Op::SeqScan(_) => {
                    sink.push(self.sort_keys_of_source(op)?)
                }
                _ => sink.push(self.analyze_sort_keys(op, parent)?),
            }
            Ok(())
        })
    }

    fn sort_keys_of_source(&self, op: &Op) -> Result<SortKeys, String> {
        match op {
            Op::FileScan(_) | Op::HTTPScan(_) => Ok(Vec::new()),
            Op::TableScan(o) => self.sort_key(&o.id),
            Op::ListerScan(o) => self.sort_key(&o.table),
            Op::SeqScan(o) => self.sort_key(&o.table),
            Op::CommitMetaScan(o) => {
                if o.tap && o.meta == "objects" {
                    // For a tap into the object stream, we compile the
                    // downstream DAG as if it were a normal query (so the
                    // optimizer can prune objects etc.) but we execute it in
                    // the end as a meta-query.
                    return self.sort_key(&o.table);
                }
                Ok(Vec::new()) //XXX is this right?
            }
            _ => Err(format!(
                "internal error: unknown source type *dag.{}",
                op.kind()
            )),
        }
    }

    /// Go's `sortKey`: the sort keys of the table `id` (Go's error if no
    /// database is attached).
    fn sort_key(&self, id: &Uuid) -> Result<SortKeys, String> {
        Ok(self.env.table(*id)?.sort_keys)
    }
}

/// Where [`Optimizer::propagate_sort_key_into`] pushes sort keys.
trait KeySink {
    fn push(&mut self, keys: SortKeys);
}

impl KeySink for Vec<SortKeys> {
    fn push(&mut self, keys: SortKeys) {
        Vec::push(self, keys)
    }
}

/// Go's condensing of an op's parents' sort keys into one: the first
/// parent's if all are the same, else none.
fn condense(parents: &[SortKeys]) -> SortKeys {
    let mut c = Condense::default();
    for p in parents {
        c.push(p.clone());
    }
    c.finish()
}

/// A [`KeySink`] that condenses the keys pushed to it (see [`condense`]).
#[derive(Default)]
struct Condense {
    first: Option<SortKeys>,
    mixed: bool,
}

impl KeySink for Condense {
    fn push(&mut self, keys: SortKeys) {
        match &self.first {
            None => self.first = Some(keys),
            Some(first) => self.mixed |= *first != keys,
        }
    }
}

impl Condense {
    fn finish(self) -> SortKeys {
        match self.first {
            Some(first) if !self.mixed => first,
            _ => Vec::new(),
        }
    }
}

/// Merges adjacent filter operators so that, e.g., "where a | where b"
/// becomes "where a and b".
///
/// Note: like Go's, this doesn't descend into the scope of an "over"
/// expression.  (Go's comment says so of `dag.OverExpr.Scope`, which no
/// longer exists.)
fn merge_filters(mut seq: Seq) -> Seq {
    walk_seq(&mut seq, &mut SeqFn(merge_filters_shallow));
    seq
}

/// Merges the adjacent filters of `seq` itself.  Go works from the next to
/// last op toward the first, merging the second of a pair into the first,
/// which nests a run of filters to the right; this does the same in one
/// pass rather than deleting each merged filter from the middle of the
/// sequence.
fn merge_filters_shallow(seq: &mut Seq) {
    if !seq
        .windows(2)
        .any(|w| matches!(w, [Op::FilterOp(_), Op::FilterOp(_)]))
    {
        return;
    }
    let mut out: Seq = Vec::with_capacity(seq.len());
    for mut op in std::mem::take(seq).into_iter().rev() {
        if let Op::FilterOp(f1) = &mut op
            && let Some(Op::FilterOp(f2)) = out.last_mut()
        {
            // Merge the second filter into the first and then delete the
            // second.
            let e2 = f2.expr.take();
            out.pop();
            f1.expr = Some(new_binary_opt("and", f1.expr.take(), e2));
        }
        out.push(op);
    }
    out.reverse();
    *seq = out;
}

pub(super) fn remove_pass_ops(seq: Seq) -> Seq {
    let mut seq = seq;
    walk_par(&mut seq, &mut |seq: &mut Seq| {
        seq.retain(|op| !matches!(op, Op::PassOp(_)));
        if seq.is_empty() {
            seq.push(pass());
        }
    });
    seq
}

/// Go's `Walk`: calls `post` on each sequence of `seq`'s parallel paths
/// (those of forks and scatters, recursively) and then on `seq`.
pub(super) fn walk_par(seq: &mut Seq, post: &mut impl FnMut(&mut Seq)) {
    grow(|| {
        for op in seq.iter_mut() {
            match op {
                Op::ForkOp(o) => o.paths.iter_mut().for_each(|p| walk_par(p, post)),
                Op::ScatterOp(o) => o.paths.iter_mut().for_each(|p| walk_par(p, post)),
                _ => {}
            }
        }
        post(seq);
    })
}

/// Go's `walkEntries`: [`walk_par`] with a `post` that may fail.
pub(super) fn walk_entries(
    seq: Seq,
    post: &mut impl FnMut(Seq) -> Result<Seq, String>,
) -> Result<Seq, String> {
    grow(|| {
        let mut seq = seq;
        for op in seq.iter_mut() {
            let paths = match op {
                Op::ForkOp(o) => &mut o.paths,
                Op::ScatterOp(o) => &mut o.paths,
                _ => continue,
            };
            for p in paths.iter_mut() {
                *p = walk_entries(std::mem::take(p), post)?;
            }
        }
        post(seq)
    })
}

fn empty_pushdown() -> dag::Pushdown {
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

fn scan_filter(e: Expr) -> dag::ScanFilter {
    dag::ScanFilter {
        has_projection: false,
        projection: Vec::new(),
        type_projection: Vec::new(),
        type_paths: Vec::new(),
        expr: Some(e),
    }
}

/// Transforms "{...{a}}" to "{a}" and then removes the duplicate fields
/// this may create while preserving the runtime's semantics for a record
/// expression, where a field of the same name as an earlier field replaces
/// it in place and a field whose value is none deletes it (so that a
/// subsequent field of that name is appended).  For example,
/// "{d:3,...{d:1},...{d:2}}" becomes "{d:2}".
fn inline_record_expr_spreads(seq: &mut Seq) {
    walk_ops(seq, &mut ExprFn(inline_record_expr_spread));
}

fn inline_record_expr_spreads_in_op(op: &mut Op) {
    walk_op_fields(op, &mut ExprFn(inline_record_expr_spread));
}

fn inline_record_expr_spread(e: &mut Expr) {
    let Expr::RecordExpr(r) = e else {
        return;
    };
    let mut elems = Vec::with_capacity(r.elems.len());
    for mut elem in std::mem::take(&mut r.elems) {
        if let RecordElem::Spread(s) = &mut elem
            && let Some(Expr::RecordExpr(r2)) = &mut s.expr
        {
            elems.append(&mut r2.elems);
            continue;
        }
        elems.push(elem);
    }
    r.elems = dedupe_record_elems(elems);
}

/// Removes duplicate fields from `elems` as described in
/// [`inline_record_expr_spreads`].  A duplicate is left in place for the
/// runtime to handle when a spread whose fields aren't known appears
/// between the two fields (since the spread might update the field) or
/// when the earlier field's value might be none at runtime (since the later
/// field would then be appended rather than replacing the earlier field in
/// place).
fn dedupe_record_elems(elems: Vec<RecordElem>) -> Vec<RecordElem> {
    // Removed fields are None, so removing one doesn't shift the rest.
    let mut out: Vec<Option<RecordElem>> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for elem in elems {
        let RecordElem::Field(f) = &elem else {
            // The spread may update any field so stop deduping across it.
            index.clear();
            out.push(Some(elem));
            continue;
        };
        let Some(&k) = index.get(&f.name) else {
            index.insert(f.name.clone(), out.len());
            out.push(Some(elem));
            continue;
        };
        let Some(RecordElem::Field(prev)) = &out[k] else {
            unreachable!()
        };
        if is_none_literal(f.value.as_ref()) {
            out[k] = None;
            index.remove(&f.name);
        } else if is_non_none_literal(prev.value.as_ref()) {
            out[k] = Some(elem);
        } else {
            index.insert(f.name.clone(), out.len());
            out.push(Some(elem));
        }
    }
    out.into_iter().flatten().collect()
}

fn is_none_literal(e: Option<&Expr>) -> bool {
    matches!(e, Some(Expr::PrimitiveExpr(p)) if p.value == "none")
}

/// Reports whether `e` is a constant that isn't none, which is all that
/// matters for deduping since none is the only value that deletes a field.
fn is_non_none_literal(e: Option<&Expr>) -> bool {
    match e {
        Some(Expr::PrimitiveExpr(p)) => p.value != "none",
        // A container expression is never none even if its elements are.
        Some(Expr::RecordExpr(_) | Expr::ArrayExpr(_) | Expr::SetExpr(_) | Expr::MapExpr(_)) => {
            true
        }
        _ => false,
    }
}

impl Optimizer<'_> {
    /// Go's `joinFilterPullup`.  Go merges the filters of all of `seq` each
    /// time it recurses into a join's input, but only the top of the input can
    /// have new adjacent filters then (the ones this appends), so `full` is
    /// false for the recursive calls and they merge only there.
    fn join_filter_pullup(&self, seq: Seq, full: bool) -> Seq {
        grow(|| {
            let seq = if full {
                merge_filters(seq)
            } else {
                let mut seq = seq;
                merge_filters_shallow(&mut seq);
                seq
            };
            // Rebuild the seq in one pass: `rest` is what's left to look at,
            // from its front (Go removes each filter from the slice, which is
            // quadratic in a long seq).
            let mut rest: VecDeque<Op> = seq.into();
            let mut seq = Seq::with_capacity(rest.len());
            while rest.len() >= 3 {
                let is_fork = matches!(&rest[0], Op::ForkOp(f) if f.paths.len() == 2);
                let join = is_join(&rest[1]);
                let is_filter = matches!(rest[2], Op::FilterOp(_));
                let (Some((style, left_alias, right_alias)), true, true) =
                    (join, is_fork, is_filter)
                else {
                    // Go panics on a join after a fork of other than two paths.
                    seq.extend(rest.pop_front());
                    continue;
                };
                let (push_left, push_right) = pushable_sides(&style);
                let Op::FilterOp(filter) = &rest[2] else {
                    unreachable!()
                };
                let pred = filter.expr.clone();
                let Op::ForkOp(fork) = &mut rest[0] else {
                    unreachable!()
                };
                let Some(pred) = pred else {
                    // Go splits the nil predicate into itself, which stays.
                    seq.extend(rest.pop_front());
                    continue;
                };
                let mut remaining = Vec::new();
                for e in split_predicate(pred) {
                    // A filter implied by e is pushed down, and e stays here
                    // unless the filter is equivalent to it.
                    let mut keep = true;
                    if push_left && let Some((pullup, exact)) = self.implied_filter(&left_alias, &e)
                    {
                        fork.paths[0].push(new_filter(pullup));
                        keep = !exact;
                    }
                    if push_right
                        && keep
                        && let Some((pullup, exact)) = self.implied_filter(&right_alias, &e)
                    {
                        fork.paths[1].push(new_filter(pullup));
                        keep = !exact;
                    }
                    if keep {
                        remaining.push(e);
                    }
                }
                let p0 = std::mem::take(&mut fork.paths[0]);
                fork.paths[0] = self.join_filter_pullup(p0, false);
                let p1 = std::mem::take(&mut fork.paths[1]);
                fork.paths[1] = self.join_filter_pullup(p1, false);
                if remaining.is_empty() {
                    // Filter has been fully pulled up and can be removed.
                    rest.remove(2);
                } else {
                    rest[2] = new_filter(build_conjunction(remaining));
                }
                seq.extend(rest.pop_front());
            }
            seq.extend(rest);
            seq
        })
    }

    /// Go's `impliedFilter`: a filter for the join input that predicate
    /// `e`, which follows the join, refers to as `alias`, and whether the
    /// filter is equivalent to `e`, or `None` if `e` implies no filter.
    /// The filter is true for each input value in a join value for which
    /// `e` is true, so applying it before the join removes only input
    /// values whose join values `e` would remove.  For an "and", the filter
    /// is the conjunction of the filters its operands imply, and for an
    /// "or", the disjunction, so, e.g., "(left.a=1 and right.b=1) or
    /// (left.a=2 and right.b=2)" implies "a=1 or a=2" for alias left.
    /// Other predicates imply filters only if they reject missing values
    /// (see [`Optimizer::rejects_missing_value`]).
    fn implied_filter(&self, alias: &str, e: &Expr) -> Option<(Expr, bool)> {
        grow(|| {
            let b = match e {
                Expr::BinaryExpr(b) if b.op == "and" || b.op == "or" => b,
                _ => {
                    let filter = pullup_expr(alias, e)?;
                    if !self.rejects_missing_value(alias, e, &filter) {
                        return None;
                    }
                    return Some((filter, true));
                }
            };
            // Go's nil operand implies no filter.
            let lhs = b.lhs.as_ref().and_then(|e| self.implied_filter(alias, e));
            let rhs = b.rhs.as_ref().and_then(|e| self.implied_filter(alias, e));
            match (lhs, rhs) {
                (Some((lhs, lexact)), Some((rhs, rexact))) => {
                    Some((new_binary(&b.op, lhs, rhs), lexact && rexact))
                }
                (Some((lhs, _)), None) if b.op == "and" => Some((lhs, false)),
                (None, Some((rhs, _))) if b.op == "and" => Some((rhs, false)),
                _ => None,
            }
        })
    }

    /// Go's `rejectsMissingValue`: whether a filter drops a missing value
    /// from a join input both for predicate `e`, which follows the join and
    /// refers to the input as `alias`, and for `pushed`, `e` as
    /// [`pullup_expr`] rewrites it to run on the input.  `pushed` reads the
    /// value as missing, but `e` reads the join's field for it as a missing
    /// field (e.g., as null in SQL), so the two can differ (e.g., for IS
    /// NULL).  Since both are deterministic and read only this one value,
    /// this evaluates them on it.
    fn rejects_missing_value(&self, alias: &str, e: &Expr, pushed: &Expr) -> bool {
        let sctx = superdb::Context::new();
        let missing: superdb_vector::Any = superdb_vector::Missing::new(1).into();
        let typ =
            sctx.must_lookup_type_record(vec![superdb::Field::new(alias, superdb::Type::MISSING)]);
        let joined: superdb_vector::Any =
            superdb_vector::Record::new(typ, vec![missing.clone()], 1).into();
        !self.may_keep(&sctx, pushed, &missing) && !self.may_keep(&sctx, e, &joined)
    }

    /// Go's `mayKeep`: whether a filter with predicate `e` might keep the
    /// value in `this`, a vector of one value.
    fn may_keep(&self, sctx: &superdb::Context, e: &Expr, this: &superdb_vector::Any) -> bool {
        match superdb_runtime::rungen::eval_on(sctx, &self.types, e, this) {
            Ok(vec) => !superdb_runtime::op::filter::bool_mask(&vec).is_empty(),
            Err(_) => true,
        }
    }
}

fn is_join(op: &Op) -> Option<(String, String, String)> {
    match op {
        Op::HashJoinOp(o) => Some((o.style.clone(), o.left_alias.clone(), o.right_alias.clone())),
        Op::JoinOp(o) => Some((o.style.clone(), o.left_alias.clone(), o.right_alias.clone())),
        _ => None,
    }
}

/// Reports whether a filter on the left or right side of a join of the
/// given style may be applied to that side's input before the join.  It
/// may not for the side that an outer join preserves when unmatched, i.e.,
/// the right side of a left join, the left side of a right join, and the
/// right side of an anti join, since filtering that input would turn
/// values that the filter removes into unmatched values instead.
pub(super) fn pushable_sides(style: &str) -> (bool, bool) {
    match style {
        "inner" | "cross" | "" => (true, true),
        "left" | "anti" => (true, false),
        "right" => (false, true),
        _ => (false, false),
    }
}

pub(super) fn build_conjunction(exprs: Vec<Expr>) -> Expr {
    let mut it = exprs.into_iter();
    let mut out = it.next().expect("build_conjunction of no exprs");
    for e in it {
        out = new_binary("and", e, out);
    }
    out
}

/// Splits `e` into its conjuncts: the operands of its "and"s, in order.
pub(super) fn split_predicate(e: Expr) -> Vec<Expr> {
    let mut out = Vec::new();
    split_into(e, &mut out);
    out
}

fn split_into(mut e: Expr, out: &mut Vec<Expr>) {
    grow(|| {
        if let Expr::BinaryExpr(b) = &mut e
            && b.op == "and"
        {
            // Go's nil operand is a conjunct of its own.
            for side in [b.lhs.take(), b.rhs.take()] {
                match side {
                    Some(side) => split_into(side, out),
                    None => out.push(missing()),
                }
            }
            return;
        }
        out.push(e)
    })
}

/// [`split_predicate`] without taking `e`.
pub(super) fn split_predicate_ref(e: &Expr) -> Vec<&Expr> {
    let mut out = Vec::new();
    split_ref_into(e, &mut out);
    out
}

fn split_ref_into<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    grow(|| match e {
        Expr::BinaryExpr(b) if b.op == "and" => {
            for side in [&b.lhs, &b.rhs].into_iter().flatten() {
                split_ref_into(side, out);
            }
        }
        e => out.push(e),
    })
}

/// A stand-in for Go's nil expression where one is split out of a
/// predicate, which no pass matches.
fn missing() -> Expr {
    dag::BadExpr {}.into()
}

/// Go's `pullupExpr`: a copy of `e` that refers to the values of a join
/// input as this rather than as `alias` if `e` refers only to them and
/// evaluating `e` on the input rather than after the join can't change its
/// result or effect, i.e., `e` is deterministic, changes no table, and has
/// no aggregate, subquery, or subexpression evaluated on other values
/// (e.g., a lambda or the cases of a match).
fn pullup_expr(alias: &str, e: &Expr) -> Option<Expr> {
    let mut e = e.clone();
    let (mut ok, mut has_path) = (true, false);
    walk_expr(
        &mut e,
        &mut ExprFn(|e: &mut Expr| match e {
            Expr::ThisExpr(t) => {
                has_path = true;
                ok = ok && t.chain.first().is_some_and(|first| first.id == alias);
            }
            Expr::CallExpr(call) => {
                // A user-defined function, whose tag is a number, might
                // call a volatile function.  We can't tell whether one
                // does because its body (in dag::Main's funcs) isn't
                // available here, and eval_on can't compile a call to it
                // either.
                ok = ok && call.tag.parse::<i64>().is_err() && !is_volatile(&call.tag);
            }
            Expr::AggExpr(_)
            | Expr::BadExpr(_)
            | Expr::MapCallExpr(_)
            | Expr::MatchExpr(_)
            | Expr::SubqueryExpr(_) => ok = false,
            _ => {}
        }),
    );
    if !ok || !has_path {
        return None;
    }
    join::strip_first_this_path_component(&mut e);
    Some(e)
}

fn lift_filter_ops(mut seq: Seq, vol: &deadfields::Volatile) -> Seq {
    walk_seq(
        &mut seq,
        &mut SeqFn(|seq: &mut Seq| {
            for i in (0..seq.len().saturating_sub(1)).rev() {
                let Op::ValuesOp(y) = &seq[i] else {
                    continue;
                };
                let [Expr::RecordExpr(re)] = y.exprs.as_slice() else {
                    continue;
                };
                let Op::FilterOp(f) = &seq[i + 1] else {
                    continue;
                };
                // Lifting a filter past a values operator that calls a
                // volatile function would skip or repeat the call.
                if has_this_with_empty_path_op(&seq[i + 1])
                    || has_subquery_with_this_op(&seq[i + 1])
                    || vol.call(&y.exprs[0])
                {
                    continue;
                }
                let Some((fields, spread)) = record_elems_fields_and_spread(&re.elems) else {
                    continue;
                };
                // Lifting would compute a costly field twice.
                if refers_to_costly_field(&seq[i + 1], &fields, spread) {
                    continue;
                }
                let mut f: FilterOp = (**f).clone();
                let mut lift_ok = true;
                if let Some(e) = &mut f.expr {
                    walk_expr(
                        e,
                        &mut ExprFn(|e: &mut Expr| {
                            if !lift_ok {
                                return;
                            }
                            let Expr::ThisExpr(this) = e else {
                                return;
                            };
                            let chain = std::mem::take(&mut this.chain);
                            let key = &chain[0].id;
                            let (new, ok) = match fields.get(key.as_str()) {
                                None => match spread {
                                    None => (no_such_field(key), true),
                                    Some(spread) => add_chain_to_expr(spread.clone(), &chain),
                                },
                                Some(e1) => add_chain_to_expr((*e1).clone(), &chain[1..]),
                            };
                            *e = new;
                            lift_ok = ok;
                        }),
                    );
                }
                if lift_ok {
                    let y = std::mem::replace(&mut seq[i], f.into());
                    seq[i + 1] = y;
                }
            }
        }),
    );
    seq
}

/// Reports whether the filter `op` refers to a field of `fields` (or,
/// through `spread`, to fields outside them) whose expression calls a
/// user-defined function or holds a subquery or a map.
fn refers_to_costly_field(op: &Op, fields: &HashMap<&str, &Expr>, spread: Option<&Expr>) -> bool {
    let Op::FilterOp(f) = op else {
        return false;
    };
    let Some(e) = &f.expr else {
        return false;
    };
    let mut e = e.clone();
    let mut costly = false;
    walk_expr(
        &mut e,
        &mut ExprFn(|e: &mut Expr| {
            if let Expr::ThisExpr(this) = e
                && let Some(first) = this.chain.first()
            {
                let field = match fields.get(first.id.as_str()) {
                    Some(f) => Some(*f),
                    None => spread,
                };
                costly = costly || field.is_some_and(is_costly);
            }
        }),
    );
    costly
}

/// Reports whether `e` calls a user-defined function (whose tag is a
/// number), directly or as a lambda, or holds a subquery or a map.
fn is_costly(e: &Expr) -> bool {
    struct Costly(bool);
    impl walk::Visitor for Costly {
        fn expr(&mut self, e: &mut Expr) {
            match e {
                Expr::CallExpr(call) if call.tag.parse::<i64>().is_ok() => self.0 = true,
                Expr::SubqueryExpr(_) | Expr::MapCallExpr(_) => self.0 = true,
                _ => {}
            }
        }
        fn lambda(&mut self, call: &mut dag::CallExpr) {
            if call.tag.parse::<i64>().is_ok() {
                self.0 = true;
            }
        }
    }
    let mut e = e.clone();
    let mut v = Costly(false);
    walk_expr(&mut e, &mut v);
    v.0
}

fn merge_values_ops(mut seq: Seq, vol: &deadfields::Volatile) -> Seq {
    walk_par(&mut seq, &mut |seq: &mut Seq| {
        // Rebuild the seq in one pass, merging each op into the last one
        // kept if they merge.
        for op in std::mem::take(seq) {
            if let Some(last) = seq.last_mut()
                && let Some(merged) = merge_values_pair(last, &op, vol)
            {
                *last = merged;
                continue;
            }
            seq.push(op);
        }
    });
    seq
}

/// Merges the values operator `v1` into the operator `next` that follows
/// it, if it can.
fn merge_values_pair(v1: &Op, next: &Op, vol: &deadfields::Volatile) -> Option<Op> {
    let Op::ValuesOp(v1) = v1 else {
        return None;
    };
    let [Expr::RecordExpr(re1)] = v1.exprs.as_slice() else {
        return None;
    };
    if has_this_with_empty_path_op(next) || has_subquery_with_this_op(next) {
        return None;
    }
    // Merging a values operator that calls a volatile function would drop
    // the call if its field isn't used or repeat it if it's used more than
    // once.
    if vol.call(&v1.exprs[0]) {
        return None;
    }
    let (fields, spread) = record_elems_fields_and_spread(&re1.elems)?;
    let mut merge_ok = true;
    let mut propagate = |e: &mut Expr| {
        if !merge_ok {
            return;
        }
        let Expr::ThisExpr(this) = e else {
            return;
        };
        let chain = std::mem::take(&mut this.chain);
        let id = &chain[0].id;
        let (new, ok) = match fields.get(id.as_str()) {
            None => match spread {
                None => (no_such_field(id), true),
                Some(spread) => add_chain_to_expr(spread.clone(), &chain),
            },
            Some(v1_expr) => add_chain_to_expr((*v1_expr).clone(), &chain[1..]),
        };
        *e = new;
        merge_ok = ok;
    };
    let mut merged = match next {
        Op::AggregateOp(op) => {
            let mut op = op.clone();
            for k in op.keys.iter_mut() {
                walk::opt_expr(&mut k.rhs, &mut ExprFn(&mut propagate));
            }
            for a in op.aggs.iter_mut() {
                walk::opt_expr(&mut a.rhs, &mut ExprFn(&mut propagate));
            }
            Op::AggregateOp(op)
        }
        Op::ValuesOp(op) => {
            let mut op = op.clone();
            walk::exprs(&mut op.exprs, &mut ExprFn(&mut propagate));
            Op::ValuesOp(op)
        }
        _ => return None,
    };
    if !merge_ok {
        return None;
    }
    inline_record_expr_spreads_in_op(&mut merged);
    Some(merged)
}

/// Reports whether `op` contains a subquery that references this after the
/// first operator of its body.  Those operators see their own values as
/// this, not the subquery's input, so the rewrites of this that merge or
/// lift an operator past a values operator would change them.
fn has_subquery_with_this_op(op: &Op) -> bool {
    let mut op = op.clone();
    let mut found = false;
    walk_op_fields(
        &mut op,
        &mut ExprFn(|e: &mut Expr| {
            if let Expr::SubqueryExpr(s) = e
                && s.body.len() > 1
                && has_this(&s.body[1..])
            {
                found = true;
            }
        }),
    );
    found
}

fn has_this(ops: &[Op]) -> bool {
    let mut ops = ops.to_vec();
    let mut found = false;
    walk_ops(
        &mut ops,
        &mut ExprFn(|e: &mut Expr| {
            if let Expr::ThisExpr(_) = e {
                found = true;
            }
        }),
    );
    found
}

fn has_this_with_empty_path_op(op: &Op) -> bool {
    let mut op = op.clone();
    let mut found = false;
    walk_op_fields(
        &mut op,
        &mut ExprFn(|e: &mut Expr| {
            if let Expr::ThisExpr(t) = e
                && t.chain.is_empty()
            {
                found = true;
            }
        }),
    );
    found
}

/// Go's `addChainToExpr`, which is roughly `e` with a dot for each element
/// of `chain`, except that it returns a `ThisExpr` when it can, descends to
/// the elements of record expressions when it can, and returns false when
/// it can't descend to an element.
fn add_chain_to_expr(mut e: Expr, chain: &[ChainElem]) -> (Expr, bool) {
    grow(|| {
        if chain.is_empty() {
            return (e, true);
        }
        match &mut e {
            Expr::RecordExpr(r) => {
                // The element to descend to: the last field of the chain's
                // first name, or the spread after which no field has it.
                let mut spread = None;
                let mut found = None;
                for (i, elem) in r.elems.iter().enumerate().rev() {
                    match elem {
                        RecordElem::Field(f) => {
                            if f.name != chain[0].id {
                                continue;
                            }
                            if spread.is_some() {
                                // Don't know which will win.
                                return (e, false);
                            }
                            found = Some(i);
                            break;
                        }
                        RecordElem::Spread(_) => {
                            if spread.is_some() {
                                // Don't know which will win.
                                return (e, false);
                            }
                            spread = Some(i);
                        }
                    }
                }
                let (i, rest) = match (found, spread) {
                    (Some(i), _) => (i, &chain[1..]),
                    (None, Some(i)) => (i, chain),
                    (None, None) => return (e, false),
                };
                let sub = match &mut r.elems[i] {
                    RecordElem::Field(f) => f.value.take(),
                    RecordElem::Spread(s) => s.expr.take(),
                };
                match sub {
                    Some(sub) => add_chain_to_expr(sub, rest),
                    // Go's nil value.
                    None => (e, false),
                }
            }
            Expr::ThisExpr(t) => {
                let mut c = std::mem::take(&mut t.chain);
                c.extend_from_slice(chain);
                (new_this(c), true)
            }
            _ => {
                for elem in chain {
                    e = DotExpr {
                        lhs: Some(e),
                        rhs: elem.id.clone(),
                        noneish: elem.noneish,
                        nullish: elem.nullish,
                    }
                    .into();
                }
                (e, true)
            }
        }
    })
}

/// The fields of `elems` by name and the spread at its front, if they're
/// only fields after an optional spread.
fn record_elems_fields_and_spread(
    elems: &[RecordElem],
) -> Option<(HashMap<&str, &Expr>, Option<&Expr>)> {
    let mut fields = HashMap::new();
    let mut spread = None;
    for (i, e) in elems.iter().enumerate() {
        match e {
            RecordElem::Field(f) => {
                // Go's nil value can't be lifted.
                fields.insert(f.name.as_str(), f.value.as_ref()?);
            }
            RecordElem::Spread(s) => {
                if i > 0 {
                    return None;
                }
                spread = Some(s.expr.as_ref()?);
            }
        }
    }
    Some((fields, spread))
}

/// The largest limit of a top that replaces a sort, since top doesn't spill
/// to disk.
const MAX_TOP_LIMIT: i64 = 1048576;

/// The largest limit of a top that replaces a sort, skip, and head.  With a
/// larger one, top can be slower than the sort since it keeps the skipped
/// values too.
const MAX_TOP_SKIP_LIMIT: i64 = 10000;

fn replace_sort_and_head_or_tail_with_top(mut seq: Seq) -> Seq {
    walk_seq(
        &mut seq,
        &mut SeqFn(|seq: &mut Seq| {
            swap_skip_and_head_after_sort(seq);
            // Rebuild the seq in one pass (Go removes each head or tail
            // from the slice, which is quadratic in a long seq).
            let mut ops = std::mem::take(seq).into_iter().peekable();
            while let Some(op) = ops.next() {
                let Op::SortOp(sort) = &op else {
                    seq.push(op);
                    continue;
                };
                let (limit, tail) = match ops.peek() {
                    Some(Op::HeadOp(op)) => (op.count, false),
                    Some(Op::TailOp(op)) => (op.count, true),
                    _ => {
                        seq.push(op);
                        continue;
                    }
                };
                if limit > MAX_TOP_LIMIT {
                    // (Go reverses the sort's order for a tail before it
                    // gets here.  See port/DIVERGENCES.md.)
                    seq.push(op);
                    continue;
                }
                let mut exprs = sort.exprs.clone();
                let mut reverse = sort.reverse;
                if tail {
                    for e in exprs.iter_mut() {
                        e.order = sortkey::reverse(e.order);
                    }
                    reverse = !reverse;
                }
                let reverse = reverse && exprs.is_empty();
                seq.push(
                    TopOp {
                        limit,
                        exprs,
                        reverse,
                    }
                    .into(),
                );
                // Drop the head or tail.
                ops.next();
            }
        }),
    );
    seq
}

/// Turns each `sort | skip m | head n` in `seq` into the equivalent
/// `sort | head m+n | skip m`, whose sort and head become a top, if m+n is
/// at most [`MAX_TOP_SKIP_LIMIT`].
fn swap_skip_and_head_after_sort(seq: &mut Seq) {
    for i in 2..seq.len() {
        let [Op::SortOp(_), Op::SkipOp(skip), Op::HeadOp(head)] = &mut seq[i - 2..=i] else {
            continue;
        };
        // Leave head 0 alone since it reads no input.  m+n might overflow.
        if head.count > 0 && head.count <= MAX_TOP_SKIP_LIMIT - skip.count {
            head.count += skip.count;
            seq.swap(i - 1, i);
        }
    }
}

/// Walks `seq` backward, setting each file scan's `Pushdown.unordered` to
/// whether the scan's values may come in any order without changing the
/// query's results.  `unordered` is whether the order of `seq`'s output
/// doesn't matter.  Returns whether the order of `seq`'s input doesn't.
///
/// Each operator decides from whether its own output's order matters
/// (`out`) whether its input's order does (`in`):
///
/// | operator                                   | `in` unordered          |
/// |--------------------------------------------|-------------------------|
/// | filter, values, put, rename, drop, unnest, | `out`: each value maps  |
/// | pass, output                               | to its own outputs      |
/// | sort                                       | `out`: it's stable, so  |
/// |                                            | ties keep input order   |
/// | combine, join, hash join                   | `out`                   |
/// | fork, switch, scatter                      | `out` for each path;    |
/// |                                            | `in` if every path's is |
/// | aggregate of only count, sum, avg, min,    | yes                     |
/// | max, dcount, and, or, union, quantile,     |                         |
/// | median                                     |                         |
/// | aggregate of any other function (collect,  | no                      |
/// | array_agg, collect_map, any, fuse, ...)    |                         |
/// | head, tail, skip, uniq, distinct (first    | no: which values come   |
/// | of each key), top (ties), count (numbers   | out depends on order    |
/// | values), infer (first values), fuse,       |                         |
/// | debug, merge                               |                         |
/// | file, table, HTTP, null and meta scans     | yes: they've no input   |
/// | any other operator                         | no                      |
///
/// Go marks every scan upstream of a sort, top, distinct or aggregate
/// unordered, through head, tail and uniq (see port/DIVERGENCES.md,
/// "optimizer: an unordered scan changes the results of head, tail, uniq,
/// distinct and sort").
fn set_pushdown_unordered(seq: &mut Seq, unordered: bool) -> bool {
    grow(|| {
        let mut unordered = unordered;
        for op in seq.iter_mut().rev() {
            unordered = match op {
                Op::FilterOp(_)
                | Op::ValuesOp(_)
                | Op::PutOp(_)
                | Op::RenameOp(_)
                | Op::DropOp(_)
                | Op::UnnestOp(_)
                | Op::PassOp(_)
                | Op::OutputOp(_)
                | Op::SortOp(_)
                | Op::CombineOp(_)
                | Op::JoinOp(_)
                | Op::HashJoinOp(_) => unordered,
                Op::ForkOp(op) => set_paths_unordered(op.paths.iter_mut(), unordered),
                Op::ScatterOp(op) => set_paths_unordered(op.paths.iter_mut(), unordered),
                Op::SwitchOp(op) => {
                    set_paths_unordered(op.cases.iter_mut().map(|c| &mut c.path), unordered)
                }
                Op::AggregateOp(op) => !is_order_sensitive_aggregate(op),
                Op::FileScan(op) => {
                    op.pushdown.unordered = unordered;
                    true
                }
                Op::HTTPScan(_)
                | Op::TableScan(_)
                | Op::NullScan(_)
                | Op::CommitMetaScan(_)
                | Op::DBMetaScan(_)
                | Op::TableMetaScan(_) => true,
                _ => false,
            };
        }
        unordered
    })
}

/// [`set_pushdown_unordered`] for each of `paths`, whose outputs' order
/// doesn't matter if `unordered`: whether every path's input's doesn't.
fn set_paths_unordered<'a>(paths: impl Iterator<Item = &'a mut Seq>, unordered: bool) -> bool {
    let mut all = true;
    for p in paths {
        all &= set_pushdown_unordered(p, unordered);
    }
    all
}

/// Whether an aggregation's results may depend on the order of its input:
/// whether it has a function not known not to.
fn is_order_sensitive_aggregate(agg: &dag::AggregateOp) -> bool {
    agg.aggs.iter().any(|a| match &a.rhs {
        Some(Expr::AggExpr(e)) => !matches!(
            e.name.as_str(),
            "count"
                | "sum"
                | "avg"
                | "min"
                | "max"
                | "dcount"
                | "and"
                | "or"
                | "union"
                | "quantile"
                | "median"
        ),
        _ => true,
    })
}

pub(super) fn is_ordered_aggregate(agg: &dag::AggregateOp) -> bool {
    agg.aggs.iter().any(|a| {
        // Go panics on an aggregation that isn't an AggExpr.
        matches!(&a.rhs, Some(Expr::AggExpr(e)) if e.name == "collect" || e.name == "array_agg")
    })
}

fn no_such_field(key: &str) -> Expr {
    let msg = format!("no such field {}", superdb::sup::quoted_name(key));
    new_call("error", vec![primitive(&superdb::sup::quoted_string(&msg))])
}

// DAG constructors (Go's dag.NewBinaryExpr etc.).

pub(super) fn new_binary(op: &str, lhs: Expr, rhs: Expr) -> Expr {
    BinaryExpr {
        op: op.to_string(),
        lhs: Some(lhs),
        rhs: Some(rhs),
    }
    .into()
}

fn new_binary_opt(op: &str, lhs: Option<Expr>, rhs: Option<Expr>) -> Expr {
    BinaryExpr {
        op: op.to_string(),
        lhs,
        rhs,
    }
    .into()
}

pub(super) fn new_call(tag: &str, args: Vec<Expr>) -> Expr {
    CallExpr {
        tag: tag.to_string(),
        args,
    }
    .into()
}

pub(super) fn new_this(chain: Chain) -> Expr {
    ThisExpr { chain }.into()
}

/// Go's `dag.NewThis(path.Chain())`.
pub(super) fn new_this_path(path: &[String]) -> Expr {
    new_this(
        path.iter()
            .map(|id| ChainElem {
                id: id.clone(),
                noneish: false,
                nullish: false,
            })
            .collect(),
    )
}

/// Go's `Chain.Path`.
pub(super) fn chain_path(chain: &[ChainElem]) -> Vec<String> {
    chain.iter().map(|e| e.id.clone()).collect()
}

pub(super) fn new_filter(e: Expr) -> Op {
    FilterOp { expr: Some(e) }.into()
}

pub(super) fn pass() -> Op {
    PassOp {}.into()
}

pub(super) fn primitive(value: &str) -> Expr {
    PrimitiveExpr {
        value: value.to_string(),
    }
    .into()
}
