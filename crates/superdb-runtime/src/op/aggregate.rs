//! The aggregate operator (Go's `runtime/op/aggregate`: `aggregate.go`,
//! `aggtable.go` and `scalar.go`).
//!
//! Go's aggregate holds all of its groups in memory (it doesn't spill), and
//! so does this one.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{
    APPLY_NONE, APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Kind, Null, RecordBuilder, apply,
    under_option,
};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::agg::BoxAgg;
use crate::expr::aggregator::Aggregator;
use crate::expr::{BoxEval, Evaluator, SuperDefuse, apply_all};
use crate::vhash;
use crate::vio::{BoxPuller, Puller};

/// Returns a builder of the records with leaf fields at `paths`.
fn record_builder(rctx: &Context, paths: &[Vec<String>]) -> Result<RecordBuilder> {
    RecordBuilder::new(&rctx.sctx, paths).map_err(|err| Error::new(err.to_string()))
}

/// The state shared by the aggregate's tables.
struct Shared {
    rctx: Arc<Context>,
    builder: RecordBuilder,
    partials_in: bool,
    partials_out: bool,
}

/// Groups values by keys and computes aggregate functions over each group
/// (Go's `Aggregate`).
pub struct Aggregate {
    parent: BoxPuller,
    defuse: SuperDefuse,
    aggs: Vec<Aggregator>,
    agg_exprs: Vec<BoxEval>,
    key_exprs: Vec<BoxEval>,
    state: State,
    /// The tables whose results remain to be returned, or `None` before
    /// EOS (Go's `results`).
    results: Option<VecDeque<SuperTable>>,
}

/// The tables of the stream so far (one per tuple of key types).
struct State {
    shared: Shared,
    patterns: Vec<crate::expr::agg::Pattern>,
    index: HashMap<Vec<Type>, usize>,
    tables: Vec<SuperTable>,
    /// The first error from consuming, which ends the query.
    err: Option<Error>,
}

impl Aggregate {
    /// Go's `New`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        rctx: &Arc<Context>,
        parent: BoxPuller,
        agg_names: Vec<Vec<String>>,
        agg_exprs: Vec<BoxEval>,
        aggs: Vec<Aggregator>,
        key_names: Vec<Vec<String>>,
        key_exprs: Vec<BoxEval>,
        partials_in: bool,
        partials_out: bool,
    ) -> Result<Aggregate> {
        let nkeys = key_names.len();
        let mut paths = key_names;
        paths.extend(agg_names);
        let mut builder = record_builder(rctx, &paths)?;
        // A plain none group key (e.g., from ok() or ?.) disappears from
        // an output record.  It's kept in a partial so the downstream
        // aggregate can group by it.
        if !partials_out {
            builder.none_drops = nkeys;
        }
        let patterns = aggs.iter().map(|a| a.pattern.clone()).collect();
        Ok(Aggregate {
            parent,
            defuse: SuperDefuse::new(rctx),
            aggs,
            agg_exprs,
            key_exprs,
            state: State {
                shared: Shared {
                    rctx: rctx.clone(),
                    builder,
                    partials_in,
                    partials_out,
                },
                patterns,
                index: HashMap::new(),
                tables: Vec::new(),
                err: None,
            },
            results: None,
        })
    }

    fn next(&mut self) -> Option<Any> {
        let results = self.results.as_mut()?;
        match results.pop_front() {
            Some(t) => Some(t.materialize(&self.state.shared)),
            None => {
                self.results = None;
                None
            }
        }
    }

    fn clear(&mut self) {
        self.state.index.clear();
        self.state.tables.clear();
    }
}

impl Puller for Aggregate {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            // Discard any partial results.
            self.clear();
            self.results = None;
            self.parent.pull(true)?;
            return Ok(None);
        }
        if self.results.is_some() {
            return Ok(self.next());
        }
        loop {
            let Some(vec) = self.parent.pull(false)? else {
                self.state.index.clear();
                self.results = Some(std::mem::take(&mut self.state.tables).into());
                return Ok(self.next());
            };
            let mut args = Vec::with_capacity(self.key_exprs.len() + self.aggs.len());
            for e in &mut self.key_exprs {
                // Keys are grouped by their encodings, so options are
                // unwrapped to group with values equal to their payloads
                // as they compare with == (and as hash join keys match).
                // An option's none is thus in the group of a plain none.
                let key = self.defuse.eval(&e.eval(&vec));
                args.push(unwrap_options(&key));
            }
            if self.state.shared.partials_in {
                for e in &mut self.agg_exprs {
                    args.push(e.eval(&vec));
                }
            } else {
                for a in &mut self.aggs {
                    args.push(a.eval(&vec));
                }
            }
            let nkeys = self.key_exprs.len();
            let state = &mut self.state;
            apply(
                APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
                &mut |args: &[Any]| {
                    state.consume(&args[..nkeys], &args[nkeys..]);
                    Some(Null::new(args[0].len()).into())
                },
                args,
            );
            if let Some(err) = self.state.err.take() {
                return Err(err);
            }
        }
    }
}

impl State {
    /// Go's `consume`.
    fn consume(&mut self, keys: &[Any], vals: &[Any]) {
        if self.err.is_some() || keys.is_empty() || keys[0].is_empty() {
            return;
        }
        let mut key_types = Vec::with_capacity(keys.len());
        for k in keys {
            if matches!(k, Any::Dynamic(_)) {
                self.err = Some(Error::new("internal error: aggregate key not ripped"));
                return;
            }
            key_types.push(k.typ());
        }
        let k = match self.index.get(&key_types) {
            Some(&k) => k,
            None => {
                let funcs = self.patterns.iter().map(|p| p()).collect();
                self.tables.push(SuperTable {
                    table: vhash::Table::new(key_types.clone()),
                    funcs,
                });
                self.index.insert(key_types, self.tables.len() - 1);
                self.tables.len() - 1
            }
        };
        if let Err(err) = self.tables[k].update(self.shared.partials_in, keys, vals) {
            self.err = Some(err);
        }
    }
}

/// The groups of one tuple of key types and their aggregate functions
/// (Go's `superTable`).
struct SuperTable {
    table: vhash::Table,
    /// One per aggregation, holding every group.
    funcs: Vec<BoxAgg>,
}

impl SuperTable {
    fn update(&mut self, partials_in: bool, keys: &[Any], args: &[Any]) -> Result<()> {
        let (key_ids, created) = self.table.find_or_insert(keys)?;
        if created > 0 {
            for f in &mut self.funcs {
                f.resize(self.table.len());
            }
        }
        for (f, arg) in self.funcs.iter_mut().zip(args) {
            if partials_in {
                f.consume_as_partial(&key_ids, arg)?;
            } else {
                f.consume(&key_ids, arg);
            }
        }
        Ok(())
    }

    fn materialize(mut self, shared: &Shared) -> Any {
        if self.table.is_empty() {
            return Null::new(0).into();
        }
        let rctx = &shared.rctx;
        let mut vecs = self.table.keys(&rctx.sctx);
        for f in &mut self.funcs {
            vecs.push(if shared.partials_out {
                f.result_as_partial(rctx)
            } else {
                f.result(rctx)
            });
        }
        // Since aggregate functions can return dynamic values, apply
        // builds the records.
        apply_all(APPLY_NONE, |vecs| shared.builder.build(vecs).into(), vecs)
    }
}

/// Go's `UnwrapOptions`: `vec` with the values of option vectors replaced
/// by their payloads (or nones).
pub(crate) fn unwrap_options(vec: &Any) -> Any {
    if !has_option_values(vec) {
        return vec.clone();
    }
    apply_all(
        APPLY_RIP_UNIONS,
        |vecs| {
            let vec = &vecs[0];
            if vec.kind() != Kind::Option {
                return vec.clone();
            }
            // Its vector is the somes, a none, or a Dynamic of the two.
            under_option(vec).any.clone()
        },
        vec![vec.clone()],
    )
}

/// Go's `hasOptionValues`.
fn has_option_values(vec: &Any) -> bool {
    match vec {
        Any::Dynamic(d) => d.values.iter().any(has_option_values),
        vec => has_option_type(&vec.typ()),
    }
}

/// Go's `hasOptionType`.
fn has_option_type(typ: &Type) -> bool {
    superdb_vector::stack::grow(|| match view(typ.under()) {
        TypeView::Option(_) => true,
        TypeView::Union(types) => types.iter().any(has_option_type),
        _ => false,
    })
}

/// The aggregate operator without grouping keys, which gives one value
/// for its whole input (Go's `scalarAggregate`).
pub struct ScalarAggregate {
    parent: BoxPuller,
    rctx: Arc<Context>,
    agg_exprs: Vec<BoxEval>,
    aggs: Vec<Aggregator>,
    builder: RecordBuilder,
    partials_in: bool,
    partials_out: bool,
    /// `None` after the result is returned, until the next pull.
    funcs: Option<Vec<BoxAgg>>,
}

impl ScalarAggregate {
    /// Go's `NewScalar`.
    pub fn new(
        rctx: &Arc<Context>,
        parent: BoxPuller,
        aggs: Vec<Aggregator>,
        agg_names: Vec<Vec<String>>,
        agg_exprs: Vec<BoxEval>,
        partials_in: bool,
        partials_out: bool,
    ) -> Result<ScalarAggregate> {
        let builder = record_builder(rctx, &agg_names)?;
        let funcs = Some(new_funcs(&aggs));
        Ok(ScalarAggregate {
            parent,
            rctx: rctx.clone(),
            agg_exprs,
            aggs,
            builder,
            partials_in,
            partials_out,
            funcs,
        })
    }

    fn result(&mut self) -> Any {
        let mut funcs = self.funcs.take().unwrap_or_else(|| new_funcs(&self.aggs));
        let vecs: Vec<Any> = funcs
            .iter_mut()
            .map(|f| {
                if self.partials_out {
                    f.result_as_partial(&self.rctx)
                } else {
                    f.result(&self.rctx)
                }
            })
            .collect();
        self.builder.build(&vecs).into()
    }
}

/// Go's `newFuncs`.
fn new_funcs(aggs: &[Aggregator]) -> Vec<BoxAgg> {
    aggs.iter()
        .map(|a| {
            let mut f = (a.pattern)();
            f.resize(1);
            f
        })
        .collect()
}

impl Puller for ScalarAggregate {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            // Discard any partial results.
            self.funcs = Some(new_funcs(&self.aggs));
            self.parent.pull(true)?;
            return Ok(None);
        }
        if self.funcs.is_none() {
            self.funcs = Some(new_funcs(&self.aggs));
            return Ok(None);
        }
        loop {
            let Some(vec) = self.parent.pull(false)? else {
                return Ok(Some(self.result()));
            };
            let vals: Vec<Any> = if self.partials_in {
                self.agg_exprs.iter_mut().map(|e| e.eval(&vec)).collect()
            } else {
                self.aggs.iter_mut().map(|a| a.eval(&vec)).collect()
            };
            if vals.is_empty() {
                continue;
            }
            let partials_in = self.partials_in;
            let funcs = self.funcs.as_mut().expect("funcs while pulling");
            let mut err = None;
            let mut zeros: Vec<u32> = Vec::new();
            apply(
                APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
                &mut |vecs: &[Any]| {
                    let n = vecs[0].len();
                    zeros.clear();
                    zeros.resize(n as usize, 0);
                    for (f, vec) in funcs.iter_mut().zip(vecs) {
                        if partials_in {
                            if let Err(e) = f.consume_as_partial(&zeros, vec) {
                                err.get_or_insert(e);
                            }
                            continue;
                        }
                        if n > 0 && f.consume_all(vec) {
                            continue;
                        }
                        f.consume(&zeros, vec);
                    }
                    Some(Null::new(n).into())
                },
                vals,
            );
            if let Some(err) = err {
                return Err(err);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use superdb_vector::{Int, to_values};

    use super::*;
    use crate::expr::This;
    use crate::expr::agg::new_pattern;

    /// A parent that returns its script in order (`None` is EOS) and
    /// records each pull's done flag.
    struct Script {
        script: VecDeque<Option<Any>>,
        dones: Arc<Mutex<Vec<bool>>>,
    }

    impl Puller for Script {
        fn pull(&mut self, done: bool) -> Result<Option<Any>> {
            self.dones.lock().unwrap().push(done);
            if done {
                // Skip the rest of the stream.
                while let Some(Some(_)) = self.script.pop_front() {}
                return Ok(None);
            }
            Ok(self.script.pop_front().flatten())
        }
    }

    fn ints(v: &[i64]) -> Option<Any> {
        Some(Int::new(Type::INT64, v.to_vec()).into())
    }

    fn script(s: Vec<Option<Any>>) -> (BoxPuller, Arc<Mutex<Vec<bool>>>) {
        let dones = Arc::new(Mutex::new(Vec::new()));
        let p = Script {
            script: s.into(),
            dones: dones.clone(),
        };
        (Box::new(p), dones)
    }

    fn sum_agg(rctx: &Arc<Context>) -> Aggregator {
        let pattern = new_pattern(rctx, "sum", false, true, &[]).unwrap();
        Aggregator::new(rctx, "sum", false, Some(Box::new(This)), None, pattern)
    }

    /// `count() by this, s:=sum(this)` on `parent`.
    fn grouped(parent: BoxPuller) -> Aggregate {
        let rctx = Context::new(superdb::Context::new());
        let count = new_pattern(&rctx, "count", false, false, &[]).unwrap();
        let aggs = vec![
            Aggregator::new(&rctx, "count", false, None, None, count),
            sum_agg(&rctx),
        ];
        Aggregate::new(
            &rctx,
            parent,
            vec![vec!["c".into()], vec!["s".into()]],
            Vec::new(),
            aggs,
            vec![vec!["k".into()]],
            vec![Box::new(This)],
            false,
            false,
        )
        .unwrap()
    }

    fn scalar(parent: BoxPuller) -> ScalarAggregate {
        let rctx = Context::new(superdb::Context::new());
        ScalarAggregate::new(
            &rctx,
            parent,
            vec![sum_agg(&rctx)],
            vec![vec!["s".into()]],
            Vec::new(),
            false,
            false,
        )
        .unwrap()
    }

    fn sup(vec: Option<Any>) -> Option<Vec<String>> {
        let mut f = superdb::sup::Formatter::new();
        vec.map(|v| to_values(&v).unwrap().iter().map(|v| f.format(v)).collect())
    }

    fn pull(p: &mut dyn Puller, done: bool) -> Option<Vec<String>> {
        sup(p.pull(done).unwrap())
    }

    fn strs(v: &[&str]) -> Option<Vec<String>> {
        Some(v.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn grouped_streams() {
        let (parent, _) = script(vec![
            ints(&[1, 2, 1]),
            ints(&[2]),
            None,
            None,
            ints(&[3]),
            None,
        ]);
        let mut agg = grouped(parent);
        assert_eq!(
            pull(&mut agg, false),
            strs(&["{k:1,c:2,s:2}", "{k:2,c:2,s:4}"])
        );
        assert_eq!(pull(&mut agg, false), None);
        // An empty stream gives nothing.
        assert_eq!(pull(&mut agg, false), None);
        assert_eq!(pull(&mut agg, false), strs(&["{k:3,c:1,s:3}"]));
        assert_eq!(pull(&mut agg, false), None);
    }

    #[test]
    fn grouped_done() {
        // Done before EOS discards the groups so far and the rest of the
        // stream, and the next stream starts afresh.
        let (parent, dones) = script(vec![ints(&[1, 2]), ints(&[5]), None, ints(&[3]), None]);
        let mut agg = grouped(parent);
        assert!(agg.pull(true).unwrap().is_none());
        assert_eq!(*dones.lock().unwrap(), [true]);
        assert_eq!(pull(&mut agg, false), strs(&["{k:3,c:1,s:3}"]));
        assert_eq!(pull(&mut agg, false), None);
    }

    #[test]
    fn grouped_done_while_returning() {
        // Done while results of other key types remain discards them
        // and, as in Go, passes done to the parent.
        let (parent, dones) = script(vec![
            ints(&[1]),
            Some(superdb_vector::Uint::new(Type::UINT8, vec![1]).into()),
            None,
            None,
            ints(&[7]),
            None,
        ]);
        let mut agg = grouped(parent);
        assert_eq!(pull(&mut agg, false), strs(&["{k:1,c:1,s:1}"]));
        assert!(agg.pull(true).unwrap().is_none());
        assert_eq!(*dones.lock().unwrap(), [false, false, false, true]);
        assert_eq!(pull(&mut agg, false), strs(&["{k:7,c:1,s:7}"]));
        assert_eq!(pull(&mut agg, false), None);
    }

    #[test]
    fn scalar_streams() {
        let (parent, dones) = script(vec![
            ints(&[1, 2]),
            ints(&[3]),
            None,
            None,
            ints(&[4]),
            ints(&[5]),
            None,
            ints(&[6]),
            None,
        ]);
        let mut agg = scalar(parent);
        assert_eq!(pull(&mut agg, false), strs(&["{s:6}"]));
        assert_eq!(pull(&mut agg, false), None);
        // An empty stream gives one result.
        assert_eq!(pull(&mut agg, false), strs(&["{s:null}"]));
        assert_eq!(pull(&mut agg, false), None);
        // Done discards the sum so far.
        assert!(agg.pull(true).unwrap().is_none());
        assert_eq!(dones.lock().unwrap().last(), Some(&true));
        assert_eq!(pull(&mut agg, false), strs(&["{s:6}"]));
        assert_eq!(pull(&mut agg, false), None);
    }
}
