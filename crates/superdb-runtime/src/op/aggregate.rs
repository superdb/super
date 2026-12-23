//! The aggregate operator (Go's `runtime/op/aggregate`: `aggregate.go`,
//! `aggtable.go` and `scalar.go`).
//!
//! Go's aggregate holds all of its groups in memory (it doesn't spill), and
//! so does this one.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{
    APPLY_NONE, APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Kind, Null, RecordBuilder, Uint, pick,
    under_option, unwrap_view,
};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::agg::BoxAgg;
use crate::expr::aggregator::Aggregator;
use crate::expr::{BoxEval, Evaluator, SuperDefuse, apply_all, apply_own};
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
    /// Whether each aggregation's function is order-sensitive.
    order_sensitive: Vec<bool>,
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
        let order_sensitive = aggs.iter().map(|a| a.order_sensitive).collect();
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
                order_sensitive,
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
            // A parent that doesn't check its context for a while (e.g., a
            // join's output) still lets cancellation through.
            self.state.shared.rctx.err()?;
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
            let mut drops = Vec::with_capacity(self.aggs.len());
            if self.state.shared.partials_in {
                for e in &mut self.agg_exprs {
                    args.push(e.eval(&vec));
                    drops.push(None);
                }
            } else {
                for a in &mut self.aggs {
                    let (arg, d) = a.eval_with_drops(&vec);
                    args.push(arg);
                    drops.push(d);
                }
            }
            let nkeys = self.key_exprs.len();
            let vals = args.split_off(nkeys);
            self.state.consume_batch(args, vals, drops);
            if let Some(err) = self.state.err.take() {
                return Err(err);
            }
        }
    }
}

impl State {
    /// Consumes a batch: its key vectors and the arguments of the
    /// aggregate functions (one per function, in order).
    ///
    /// As Go does, this applies [`State::consume`] to the keys and the
    /// arguments together, ripping every one that mixes types, so each
    /// function sees the values of a batch grouped by the types of all the
    /// keys and arguments.  That's fine except for the functions whose
    /// results depend on the order of their values (collect, array_agg,
    /// collect_map), whose order would then depend on the batch
    /// boundaries and the other functions of the aggregate
    /// (port/DIVERGENCES.md, "aggregate: collect out of order within a
    /// batch").  They're left out of the apply and get their values in
    /// input order from [`State::consume_in_order`].
    ///
    /// `drops` holds, for each function, the values its filter drops, if
    /// the function leaves them out (see [`Aggregator::eval_with_drops`]).
    /// They go along through the apply, picked as the arguments are.
    fn consume_batch(&mut self, keys: Vec<Any>, vals: Vec<Any>, drops: Vec<Option<Any>>) {
        let nkeys = keys.len();
        let (sensitive, rest): (Vec<_>, Vec<_>) = vals
            .into_iter()
            .zip(drops)
            .enumerate()
            .partition(|(i, _)| self.order_sensitive[*i]);
        let ordered_keys = (!sensitive.is_empty()).then(|| keys.clone());
        let nrest = rest.len();
        let mut args = keys;
        let mut rest_funcs = Vec::with_capacity(nrest);
        let mut masks = Vec::new();
        // For each function in rest_funcs, the position of its drops in
        // masks.
        let mut mask_at = Vec::with_capacity(nrest);
        for (i, (val, drops)) in rest {
            rest_funcs.push(i);
            args.push(val);
            mask_at.push(drops.map(|d| {
                masks.push(d);
                masks.len() - 1
            }));
        }
        args.extend(masks);
        apply_own(
            APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
            &mut |args: &[Any]| {
                let (keys, rest) = args.split_at(nkeys);
                let (vals, masks) = rest.split_at(nrest);
                let drops: Vec<Option<&Any>> =
                    mask_at.iter().map(|m| m.map(|m| &masks[m])).collect();
                self.consume(keys, &rest_funcs, vals, &drops);
                Some(Null::new(args[0].len()).into())
            },
            args,
        );
        if let Some(keys) = ordered_keys {
            // No order-sensitive function leaves out filtered values.
            let (funcs, vals): (Vec<usize>, Vec<Any>) =
                sensitive.into_iter().map(|(i, (v, _))| (i, v)).unzip();
            self.consume_in_order(keys, &funcs, &vals);
        }
    }

    /// Go's `consume`, for the functions `funcs` (indexes of the
    /// aggregations), their arguments `vals` and the values their filters
    /// drop, `drops`.  It makes the groups of keys it hasn't seen.
    fn consume(&mut self, keys: &[Any], funcs: &[usize], vals: &[Any], drops: &[Option<&Any>]) {
        if self.err.is_some() || keys.is_empty() || keys[0].is_empty() {
            return;
        }
        let Some(k) = self.table_for(keys) else {
            return;
        };
        if let Err(err) = self.tables[k].update(self.shared.partials_in, keys, funcs, vals, drops) {
            self.err = Some(err);
        }
    }

    /// Consumes the arguments `vals` of the order-sensitive functions
    /// `funcs` in input order: rips only the keys, to find each value's
    /// table and group (made by [`State::consume`] already), and gives
    /// each function the values of a table's slots in order.
    fn consume_in_order(&mut self, keys: Vec<Any>, funcs: &[usize], vals: &[Any]) {
        if self.err.is_some() || keys.is_empty() || keys[0].is_empty() {
            return;
        }
        // For each table touched, its slots and their groups, in the
        // order the tables were touched.
        let mut touched: Vec<(usize, Vec<u32>, Vec<u32>)> = Vec::new();
        for (keys, slots) in rip_with_slots(APPLY_RIP_UNIONS | APPLY_RIP_SUPERS, keys) {
            if keys[0].is_empty() {
                continue;
            }
            let Some(k) = self.table_for(&keys) else {
                return;
            };
            let t = &mut self.tables[k];
            let (key_ids, created) = match t.table.find_or_insert(&keys) {
                Ok(found) => found,
                Err(err) => {
                    self.err = Some(err);
                    return;
                }
            };
            if created > 0 {
                // consume made every group, unless it stopped at an error.
                for f in &mut t.funcs {
                    f.resize(t.table.len());
                }
            }
            match touched.iter_mut().find(|(tk, _, _)| *tk == k) {
                Some((_, s, g)) => {
                    s.extend_from_slice(&slots);
                    g.extend_from_slice(&key_ids);
                }
                None => touched.push((k, slots, key_ids)),
            }
        }
        let n = vals.first().map_or(0, |v| v.len()) as usize;
        for (k, slots, groups) in touched {
            // The slots of a table touched by more than one piece of the
            // keys (e.g., 1 and 1::(int64|string), or keys from records of
            // different types) are back in order.
            let (slots, groups) = sort_slots(slots, groups);
            let all = slots.len() == n;
            let t = &mut self.tables[k];
            for (&i, arg) in funcs.iter().zip(vals) {
                let f = &mut t.funcs[i];
                let res = consume_in_order(arg, (!all).then_some(&slots[..]), |range, vec| {
                    if self.shared.partials_in {
                        f.consume_as_partial(&groups[range], vec)
                    } else {
                        f.consume(&groups[range], vec);
                        Ok(())
                    }
                });
                if let Err(err) = res {
                    self.err = Some(err);
                    return;
                }
            }
        }
    }

    /// Returns the index of the table for the types of `keys`, making it if
    /// need be, or `None` after setting the error if a key isn't ripped.
    fn table_for(&mut self, keys: &[Any]) -> Option<usize> {
        let mut key_types = Vec::with_capacity(keys.len());
        for k in keys {
            if matches!(k, Any::Dynamic(_)) {
                self.err = Some(Error::new("internal error: aggregate key not ripped"));
                return None;
            }
            key_types.push(k.typ());
        }
        if let Some(&k) = self.index.get(&key_types) {
            return Some(k);
        }
        let funcs = self.patterns.iter().map(|p| p()).collect();
        self.tables.push(SuperTable {
            table: vhash::Table::new(key_types.clone()),
            funcs,
        });
        self.index.insert(key_types, self.tables.len() - 1);
        Some(self.tables.len() - 1)
    }
}

/// The groups and the values of `arg` (one per group) that a filter
/// kept, given `drops`, a vector of a 1 for each value it dropped and a
/// 0 for each it kept (see [`Aggregator::eval_with_drops`]), or `None` if
/// it kept them all.
fn kept(groups: &[u32], arg: &Any, drops: Option<&Any>) -> Option<(Vec<u32>, Any)> {
    let drops = slot_numbers(drops?);
    if drops.iter().all(|&d| d == 0) {
        return None;
    }
    let index: Vec<u32> = (0..drops.len() as u32)
        .filter(|&i| drops[i as usize] == 0)
        .collect();
    let groups = index.iter().map(|&i| groups[i as usize]).collect();
    Some((groups, pick(arg, &index)))
}

/// Returns `slots` sorted, with `groups` (one per slot) in the same order.
fn sort_slots(slots: Vec<u32>, groups: Vec<u32>) -> (Vec<u32>, Vec<u32>) {
    if slots.windows(2).all(|w| w[0] < w[1]) {
        return (slots, groups);
    }
    let mut pairs: Vec<(u32, u32)> = slots.into_iter().zip(groups).collect();
    pairs.sort_unstable();
    pairs.into_iter().unzip()
}

/// Rips `vecs` as [`apply`] does with `opt`, returning each piece (the
/// ripped vectors of one combination of types) with the slots of `vecs`
/// it holds, in increasing order.
fn rip_with_slots(opt: superdb_vector::ApplyOpt, mut vecs: Vec<Any>) -> Vec<(Vec<Any>, Vec<u32>)> {
    #[cfg(test)]
    tests::IN_ORDER_RIPS.with(|c| c.set(c.get() + 1));
    let n = vecs.first().map_or(0, |v| v.len());
    // The slot numbers go along as a vector that apply picks from but
    // doesn't rip.
    vecs.push(Uint::new(Type::UINT32, (0..u64::from(n)).collect()).into());
    let mut pieces = Vec::new();
    apply_own(
        opt,
        &mut |vecs: &[Any]| {
            let (last, rest) = vecs.split_last().expect("slot vector");
            pieces.push((rest.to_vec(), slot_numbers(last)));
            Some(Null::new(last.len()).into())
        },
        vecs,
    );
    pieces
}

/// The values of a vector of slot numbers made by [`rip_with_slots`]
/// (or of drops: see [`kept`]), which apply may have picked from.
fn slot_numbers(vec: &Any) -> Vec<u32> {
    let (vec, index) = unwrap_view(vec);
    let Any::Uint(u) = vec else {
        panic!("aggregate: slot numbers aren't a uint vector");
    };
    match index {
        Some(index) => index.iter().map(|&i| u.values[i as usize] as u32).collect(),
        None => u.values.iter().map(|&v| v as u32).collect(),
    }
}

/// Calls `consume` with the values of `arg` at `slots` (all of its slots
/// if `None`) in order, ripped into runs of consecutive slots whose values
/// have one type, as [`apply`] would rip them but without reordering:
/// `consume` gets the range of the run's positions among the slots and
/// its values.  An argument in a [`NoRip`](superdb_vector::NoRip) goes to
/// `consume` whole.  Stops at the first error `consume` returns.
fn consume_in_order(
    arg: &Any,
    slots: Option<&[u32]>,
    mut consume: impl FnMut(std::ops::Range<usize>, &Any) -> Result<()>,
) -> Result<()> {
    #[cfg(test)]
    tests::IN_ORDER_RIPS.with(|c| c.set(c.get() + 1));
    let (vec, no_rip) = match arg {
        Any::NoRip(r) => (&r.any, true),
        vec => (vec, false),
    };
    let vec = match slots {
        Some(slots) => pick(vec, slots),
        None => vec.clone(),
    };
    let n = vec.len() as usize;
    if no_rip {
        return consume(0..n, &vec);
    }
    let mut pieces = rip_with_slots(APPLY_RIP_UNIONS | APPLY_RIP_SUPERS, vec![vec]);
    if pieces.len() == 1 {
        let (vecs, _) = pieces.pop().expect("one piece");
        return consume(0..n, &vecs[0]);
    }
    // The piece holding each slot and the slot's position in it.
    let mut owner = vec![(0, 0); n];
    for (p, (_, piece_slots)) in pieces.iter().enumerate() {
        for (pos, &slot) in piece_slots.iter().enumerate() {
            owner[slot as usize] = (p, pos as u32);
        }
    }
    let mut start = 0;
    while start < n {
        let (p, first) = owner[start];
        let mut end = start + 1;
        while end < n && owner[end].0 == p {
            end += 1;
        }
        let piece = &pieces[p].0[0];
        if end - start == piece.len() as usize {
            consume(start..end, piece)?;
        } else {
            let index: Vec<u32> = (first..first + (end - start) as u32).collect();
            consume(start..end, &pick(piece, &index))?;
        }
        start = end;
    }
    Ok(())
}

/// The groups of one tuple of key types and their aggregate functions
/// (Go's `superTable`).
struct SuperTable {
    table: vhash::Table,
    /// One per aggregation, holding every group.
    funcs: Vec<BoxAgg>,
}

impl SuperTable {
    /// Finds or makes the groups of `keys` and gives the functions `funcs`
    /// their arguments `args`, less the values their filters drop,
    /// `drops`.
    fn update(
        &mut self,
        partials_in: bool,
        keys: &[Any],
        funcs: &[usize],
        args: &[Any],
        drops: &[Option<&Any>],
    ) -> Result<()> {
        let (key_ids, created) = self.table.find_or_insert(keys)?;
        if created > 0 {
            for f in &mut self.funcs {
                f.resize(self.table.len());
            }
        }
        for ((&i, arg), drops) in funcs.iter().zip(args).zip(drops) {
            let kept = kept(&key_ids, arg, *drops);
            let (groups, arg) = match &kept {
                Some((ids, _)) if ids.is_empty() => continue,
                Some((ids, arg)) => (&ids[..], arg),
                None => (&key_ids[..], arg),
            };
            let f = &mut self.funcs[i];
            if partials_in {
                f.consume_as_partial(groups, arg)?;
            } else {
                f.consume(groups, arg);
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
            let (vals, drops): (Vec<Any>, Vec<Option<Any>>) = if self.partials_in {
                self.agg_exprs
                    .iter_mut()
                    .map(|e| (e.eval(&vec), None))
                    .unzip()
            } else {
                self.aggs
                    .iter_mut()
                    .map(|a| a.eval_with_drops(&vec))
                    .unzip()
            };
            if vals.is_empty() {
                continue;
            }
            // As in State::consume_batch, Go's apply rips all the arguments
            // together except those of the order-sensitive functions, which
            // see their values in input order.
            let partials_in = self.partials_in;
            let funcs = self.funcs.as_mut().expect("funcs while pulling");
            let (sensitive, rest): (Vec<_>, Vec<_>) = vals
                .into_iter()
                .zip(drops)
                .enumerate()
                .partition(|(i, _)| self.aggs[*i].order_sensitive);
            let nrest = rest.len();
            let mut rest_funcs = Vec::with_capacity(nrest);
            let mut rest_vals = Vec::with_capacity(nrest);
            let mut masks = Vec::new();
            // For each function in rest_funcs, the position of the values
            // its filter drops in masks (see State::consume_batch).
            let mut mask_at = Vec::with_capacity(nrest);
            for (i, (val, drops)) in rest {
                rest_funcs.push(i);
                rest_vals.push(val);
                mask_at.push(drops.map(|d| {
                    masks.push(d);
                    masks.len() - 1
                }));
            }
            rest_vals.extend(masks);
            let mut err = None;
            let mut zeros: Vec<u32> = Vec::new();
            if nrest > 0 {
                apply_own(
                    APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
                    &mut |vecs: &[Any]| {
                        let n = vecs[0].len();
                        zeros.clear();
                        zeros.resize(n as usize, 0);
                        let (vals, masks) = vecs.split_at(nrest);
                        for ((&i, vec), m) in rest_funcs.iter().zip(vals).zip(&mask_at) {
                            let kept = kept(&zeros, vec, m.map(|m| &masks[m]));
                            let (groups, vec) = match &kept {
                                Some((ids, _)) if ids.is_empty() => continue,
                                Some((ids, vec)) => (&ids[..], vec),
                                None => (&zeros[..], vec),
                            };
                            let f = &mut funcs[i];
                            if partials_in {
                                if let Err(e) = f.consume_as_partial(groups, vec) {
                                    err.get_or_insert(e);
                                }
                                continue;
                            }
                            if !groups.is_empty() && f.consume_all(vec) {
                                continue;
                            }
                            f.consume(groups, vec);
                        }
                        Some(Null::new(n).into())
                    },
                    rest_vals,
                );
            }
            for (i, (vec, _)) in &sensitive {
                if err.is_some() {
                    break;
                }
                let f = &mut funcs[*i];
                zeros.clear();
                zeros.resize(vec.len() as usize, 0);
                let res = consume_in_order(vec, None, |range, vec| {
                    if partials_in {
                        return f.consume_as_partial(&zeros[range], vec);
                    }
                    if !vec.is_empty() && f.consume_all(vec) {
                        return Ok(());
                    }
                    f.consume(&zeros[range], vec);
                    Ok(())
                });
                if let Err(e) = res {
                    err = Some(e);
                }
            }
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

    thread_local! {
        /// How many times the in-order path ripped a vector
        /// ([`rip_with_slots`] and [`consume_in_order`]): the cost Go's
        /// one apply over all the arguments avoids, which only the
        /// order-sensitive functions should pay.
        pub(super) static IN_ORDER_RIPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// A batch of the SUP values `vals`, of mixed types.
    fn mixed(rctx: &Arc<Context>, vals: &[&str]) -> Option<Any> {
        let mut b = superdb_vector::DynamicValueBuilder::new();
        for v in vals {
            b.write_value(
                &rctx.sctx,
                &superdb::sup::parse_value(&rctx.sctx, v).unwrap(),
            );
        }
        Some(b.build(&rctx.sctx))
    }

    /// An aggregation of `name(this)`.
    fn agg(rctx: &Arc<Context>, name: &str) -> Aggregator {
        let pattern = new_pattern(rctx, name, false, true, &[]).unwrap();
        Aggregator::new(rctx, name, false, Some(Box::new(This)), None, pattern)
    }

    /// Runs `funcs` over a mixed-type batch, grouped by `this` and as a
    /// scalar, and returns how many in-order rips that took.
    fn in_order_rips(funcs: &[&str]) -> usize {
        let vals = [
            "1",
            "\"a\"",
            "2",
            "1::(int64|string)",
            "{x:1}",
            "null",
            "2.5",
            "true",
        ];
        IN_ORDER_RIPS.with(|c| c.set(0));
        let rctx = Context::new(superdb::Context::new());
        let (parent, _) = script(vec![mixed(&rctx, &vals), mixed(&rctx, &vals), None]);
        let names: Vec<_> = (0..funcs.len()).map(|i| vec![format!("f{i}")]).collect();
        let aggs = funcs.iter().map(|f| agg(&rctx, f)).collect();
        let mut g = Aggregate::new(
            &rctx,
            parent,
            names.clone(),
            Vec::new(),
            aggs,
            vec![vec!["k".into()]],
            vec![Box::new(This)],
            false,
            false,
        )
        .unwrap();
        while g.pull(false).unwrap().is_some() {}
        let (parent, _) = script(vec![mixed(&rctx, &vals), mixed(&rctx, &vals), None]);
        let aggs = funcs.iter().map(|f| agg(&rctx, f)).collect();
        let mut s =
            ScalarAggregate::new(&rctx, parent, aggs, names, Vec::new(), false, false).unwrap();
        assert!(s.pull(false).unwrap().is_some());
        IN_ORDER_RIPS.with(|c| c.get())
    }

    #[test]
    fn only_order_sensitive_functions_rip_in_order() {
        // The order-insensitive functions are consumed as Go consumes
        // them, by one apply over the keys and all their arguments: the
        // per-function ripping of the in-order path costs about 30% on
        // batches of mixed types, so it must not come back for them.
        let insensitive = [
            "any", "avg", "count", "dcount", "fuse", "max", "min", "sum", "and", "or",
        ];
        assert_eq!(in_order_rips(&insensitive), 0);
        // The order-sensitive ones do take the in-order path.
        assert!(in_order_rips(&["collect", "sum"]) > 0);
        assert!(in_order_rips(&["collect_map"]) > 0);
    }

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
