//! Parallelizing scans and lifting operators into parallel paths.
//!
//! Go: `compiler/optimizer/parallelize.go`.

use superdb_dag::{AggregateOp, CombineOp, HeadOp, Main, MergeOp, Op, Seq, SortExpr};

use super::op::is_key_of_aggregate;
use super::sortkey::{SortKeys, nulls_max};
use super::walk::{OpFn, walk_op_fields};
use super::{
    Optimizer, is_ordered_aggregate, new_this_path, pass, remove_pass_ops, walk_entries, walk_par,
};

impl Optimizer<'_> {
    /// Tries to parallelize the DAG by splitting each source path as much
    /// as possible of the sequence into `concurrency` parallel branches.
    pub fn parallelize(&mut self, main: &mut Main, concurrency: usize) -> Result<(), String> {
        // Compute the number of parallel paths across all input sources to
        // achieve the desired level of concurrency.  At some point, we
        // should use a semaphore here and let each possible path use the
        // max concurrency.
        if self.nent == 0 {
            return Ok(());
        }
        let concurrency = (concurrency / self.nent).max(2);
        for m in main.materialized_defs.iter_mut() {
            let body = std::mem::take(&mut m.body);
            m.body = self.parallelize_seq(body, concurrency)?;
        }
        let body = std::mem::take(&mut main.body);
        main.body = self.parallelize_seq(body, concurrency)?;
        Ok(())
    }

    fn parallelize_seq(&mut self, seq: Seq, concurrency: usize) -> Result<Seq, String> {
        let mut seq = walk_entries(seq, &mut |mut seq: Seq| {
            if seq.is_empty() {
                return Ok(seq);
            }
            let (front_len, parallel) = if let Some((front_len, rest)) = match_source(&seq) {
                // We parallelize the scanning to achieve the desired
                // concurrency, then the step below pulls downstream
                // operators into the parallel branches when possible,
                // e.g., to parallelize aggregations etc.
                (front_len, self.parallelize_seq_scan(rest, concurrency)?)
            } else if let Op::FileScan(scan) = &seq[0]
                && scan.pushdown.unordered
            {
                // The paths take the scan's vectors as they come, so the
                // order of its values mustn't matter (e.g., a sort is
                // stable).  Go parallelizes any file scan.
                (1, self.parallelize_file_scan(&seq[1..], concurrency)?)
            } else {
                (0, None)
            };
            let Some(parallel) = parallel else {
                // Leave the source path unmodified.
                return Ok(seq);
            };
            // Replace the source path with the parallelized gadget.
            seq.truncate(front_len);
            seq.extend(parallel);
            Ok(seq)
        })?;
        self.optimize_parallels(&mut seq);
        Ok(remove_pass_ops(seq))
    }

    fn parallelize_file_scan(&self, seq: &[Op], replicas: usize) -> Result<Option<Seq>, String> {
        // Prepend a pass so we can parallelize seq[0].
        let mut seq: Seq = std::iter::once(pass()).chain(seq.iter().cloned()).collect();
        let (n, sort_exprs, _) = self.concurrent_path(&seq, &Vec::new())?;
        if n < seq.len() && matches!(seq[n], Op::AggregateOp(_) | Op::SortOp(_) | Op::TopOp(_)) {
            return Ok(Some(parallelize_head(&mut seq, n, sort_exprs, replicas)));
        }
        Ok(None)
    }

    fn parallelize_seq_scan(&self, seq: &[Op], replicas: usize) -> Result<Option<Seq>, String> {
        let Op::SeqScan(scan) = &seq[0] else {
            return Ok(None);
        };
        if seq.len() == 1 && scan.pushdown.data_filter.is_none() {
            // We don't try to parallelize the path if it's simply scanning
            // and does no other work.  We might want to revisit this down
            // the road if the system would benefit for parallel reading and
            // merging.
            return Ok(None);
        }
        let src_sort_keys = self.sort_keys_of_source(&seq[0])?;
        if src_sort_keys.len() > 1 {
            // XXX Don't yet support multi-key ordering.  See Issue #2657.
            return Ok(None);
        }
        // concurrent_path will check that the path consisting of the
        // original source sequence and any lifted sequence is still
        // parallelizable.
        let (n, sort_exprs, _) = self.concurrent_path(&seq[1..], &src_sort_keys)?;
        let mut seq = seq.to_vec();
        Ok(Some(parallelize_head(
            &mut seq,
            n + 1,
            sort_exprs,
            replicas,
        )))
    }

    pub(super) fn optimize_parallels(&self, seq: &mut Seq) {
        walk_par(seq, &mut |seq: &mut Seq| {
            for i in 0..seq.len().saturating_sub(1) {
                self.lift_into_par_paths(&mut seq[i..]);
            }
        });
    }

    /// Examines `seq` to see if there's an opportunity to lift operations
    /// downstream from a parallel op into its parallel paths to enhance
    /// concurrency.  If so, it modifies the sequential ops in place.
    fn lift_into_par_paths(&self, seq: &mut [Op]) {
        if seq.len() < 2 {
            // Need a parallel, an optional merge/combine, and something
            // downstream.
            return;
        }
        if !matches!(seq[0], Op::ScatterOp(_) | Op::ForkOp(_)) {
            return;
        }
        let (egress, merge) = match &seq[1] {
            Op::MergeOp(m) => (2, Some(m.clone())),
            Op::CombineOp(_) => (2, None),
            _ => (1, None),
        };
        if egress >= seq.len() {
            return;
        }
        let (front, rest) = seq.split_at_mut(egress);
        let paths = match &mut front[0] {
            Op::ScatterOp(s) => &mut s.paths,
            Op::ForkOp(f) => &mut f.paths,
            _ => unreachable!(),
        };
        // The ops to put in the place of the merge or combine (seq[1]) and
        // of the op after it (seq[2]), if the lifted op calls for them.
        let mut replace: Option<(Op, Option<Op>)> = None;
        match &mut rest[0] {
            Op::AggregateOp(op) => {
                // To decompose the aggregate, we split the flowgraph into
                // branches that run up to and including an aggregate,
                // followed by a post-merge aggregate that composes the
                // results.  Copy the aggregator into the tail of the trunk
                // and arrange for partials to flow between them.
                if op.partials_in || op.partials_out {
                    // Need an unmodified aggregate to split into its
                    // partials pieces.
                    return;
                }
                if merge.is_some() && is_ordered_aggregate(op) {
                    // Partials would lose the merged order.
                    return;
                }
                for path in paths.iter_mut() {
                    let mut partial: AggregateOp = (**op).clone();
                    partial.partials_out = true;
                    path.push(partial.into());
                }
                op.partials_in = true;
                // The upstream aggregators will compute any key expressions
                // so the ingress aggregator should simply reference the key
                // by its name.  This loop updates the ingress to do so.
                for k in op.keys.iter_mut() {
                    k.rhs = k.lhs.clone();
                }
            }
            Op::SortOp(op) => {
                if op.exprs.is_empty() {
                    return;
                }
                for path in paths.iter_mut() {
                    path.push(Op::SortOp(op.clone()));
                }
                let merge: Op = MergeOp {
                    exprs: op.exprs.clone(),
                }
                .into();
                replace = Some((merge, (egress > 1).then(pass)));
            }
            Op::TopOp(op) => {
                if op.exprs.is_empty() {
                    return;
                }
                for path in paths.iter_mut() {
                    path.push(Op::TopOp(op.clone()));
                }
                if egress == 2 {
                    // A merge or combine follows the parallel op.  Use its
                    // slot and the top's for a merge on the top's keys and
                    // a head.
                    let merge: Op = MergeOp {
                        exprs: op.exprs.clone(),
                    }
                    .into();
                    let head: Op = HeadOp { count: op.limit }.into();
                    replace = Some((merge, Some(head)));
                }
                // With no merge or combine, leave the top in place to
                // combine the paths' tops, as with head and tail.
            }
            // Copy the head or tail into the parallel path and leave the
            // original in place which will apply another head or tail after
            // the merge.
            op @ (Op::HeadOp(_) | Op::TailOp(_)) => {
                for path in paths.iter_mut() {
                    path.push(op.clone());
                }
            }
            op @ (Op::DropOp(_)
            | Op::FilterOp(_)
            | Op::PutOp(_)
            | Op::RenameOp(_)
            | Op::ValuesOp(_)) => {
                if let Some(merge) = &merge {
                    // See if this op would disrupt the merge-on key.
                    let merge_key = match self
                        .propagate_sort_key_op(&Op::MergeOp(merge.clone()), &[Vec::new()])
                    {
                        Ok(k) if !k[0].is_empty() => k,
                        // Bail if there's a merge with a non-key expression.
                        _ => return,
                    };
                    match self.propagate_sort_key_op(op, &merge_key) {
                        Ok(key) if key[0] == merge_key[0] => {}
                        // This operator destroys the merge order so we
                        // cannot lift it up into the parallel legs in front
                        // of the merge.
                        _ => return,
                    }
                }
                for path in paths.iter_mut() {
                    path.push(op.clone());
                }
                // This will get removed later.
                *op = pass();
            }
            _ => {}
        }
        if let Some((one, two)) = replace {
            seq[1] = one;
            if let Some(two) = two {
                seq[2] = two;
            }
        }
    }

    /// Returns the length of the largest path within `seq` from front to
    /// end that can be parallelized and run concurrently while preserving
    /// its semantics where the input to `seq` is known to have an order
    /// defined by `sort_keys` (or none if unknown), the sort order at exit
    /// from that path, and whether the order is required.  If `sort_keys`
    /// is empty, then the concurrent path is allowed to include operators
    /// that do not guarantee an output order.
    pub(super) fn concurrent_path(
        &self,
        seq: &[Op],
        sort_keys: &SortKeys,
    ) -> Result<(usize, Vec<SortExpr>, bool), String> {
        let mut sort_keys = sort_keys.clone();
        for (k, op) in seq.iter().enumerate() {
            match op {
                // This should be a boolean in op.go that defines whether
                // function can be parallelized... need to think through
                // what the meaning is here exactly.  This is all still a
                // bit of a heuristic.  See #2660 and #2661.
                Op::AggregateOp(op) => {
                    if is_ordered_aggregate(op) {
                        return Ok((0, Vec::new(), false));
                    }
                    // We want input sorted when we are preserving order into
                    // aggregate so we can release values incrementally which
                    // is really important when doing a head on the aggregate
                    // results.
                    if is_key_of_aggregate(op, &sort_keys) {
                        // Keep the input ordered so we can incrementally
                        // release results from the aggregate as a streaming
                        // operation.
                        return Ok((k, sort_exprs_for_sort_keys(&sort_keys), true));
                    }
                    return Ok((k, Vec::new(), false));
                }
                Op::CountOp(_) => return Ok((k, Vec::new(), true)),
                Op::SortOp(op) => {
                    if op.exprs.is_empty() {
                        // No analysis for sort without expression since we
                        // can't parallelize the heuristic.  We should
                        // revisit these semantics and define a global order
                        // across types.
                        return Ok((0, Vec::new(), false));
                    }
                    return Ok((k, op.exprs.clone(), false));
                }
                Op::TopOp(op) => {
                    if op.exprs.is_empty() {
                        // No analysis for top without expression since we
                        // can't parallelize the heuristic.
                        return Ok((0, Vec::new(), false));
                    }
                    return Ok((k, op.exprs.clone(), false));
                }
                // XXX At some point Load should have an optimization where
                // if the upstream sort is the same as the Load destination
                // sort we request a merge and set the Load operator to do a
                // sorted write.
                Op::LoadOp(_) => return Ok((k, Vec::new(), false)),
                Op::SwitchOp(_) => {
                    if has_aggregate(op) {
                        return Ok((0, Vec::new(), false));
                    }
                    return Ok((k, sort_exprs_for_sort_keys(&sort_keys), true));
                }
                Op::DistinctOp(_)
                | Op::ForkOp(_)
                | Op::HeadOp(_)
                | Op::ScatterOp(_)
                // Go leaves skip out, so each branch skips (see
                // port/DIVERGENCES.md).
                | Op::SkipOp(_)
                | Op::TailOp(_)
                | Op::UniqOp(_)
                | Op::FuseOp(_)
                | Op::HashJoinOp(_)
                | Op::InferOp(_)
                | Op::JoinOp(_)
                | Op::OutputOp(_) => return Ok((k, sort_exprs_for_sort_keys(&sort_keys), true)),
                _ => {
                    let next = self.analyze_sort_keys(op, &sort_keys)?;
                    if !sort_keys.is_empty() && next.is_empty() {
                        return Ok((k, sort_exprs_for_sort_keys(&sort_keys), true));
                    }
                    sort_keys = next;
                }
            }
        }
        Ok((seq.len(), sort_exprs_for_sort_keys(&sort_keys), true))
    }
}

/// The source at the front of `seq` and the rest of it: a lister, an
/// optional slicer and a sequence scan, as Go's `matchSource` matches them.
/// Returns the length of the lister and slicer and the rest.
fn match_source(seq: &[Op]) -> Option<(usize, &[Op])> {
    let Op::ListerScan(_) = seq.first()? else {
        return None;
    };
    let n = if let Some(Op::SlicerOp(_)) = seq.get(1) {
        2
    } else {
        1
    };
    // Go panics without a SeqScan, which the optimizer always puts here.
    matches!(seq.get(n)?, Op::SeqScan(_)).then_some((n, &seq[n..]))
}

fn parallelize_head(seq: &mut Seq, n: usize, sort_exprs: Vec<SortExpr>, replicas: usize) -> Seq {
    let tail = seq.split_off(n);
    let head = std::mem::take(seq);
    let paths = (0..replicas).map(|_| head.clone()).collect();
    let merge: Op = if !sort_exprs.is_empty() {
        // At this point, we always insert a merge as we don't know if the
        // downstream DAG requires the sort order.  A later step will look
        // at the fanin from this parallel structure and see if the merge
        // can be removed while also pushing additional ops from the output
        // segment up into the parallel branches to enhance concurrency.
        MergeOp { exprs: sort_exprs }.into()
    } else {
        CombineOp {}.into()
    };
    let mut out: Seq = vec![superdb_dag::ScatterOp { paths }.into(), merge];
    out.extend(tail);
    out
}

/// Whether there's an aggregate within `op`.
fn has_aggregate(op: &Op) -> bool {
    let mut op = op.clone();
    let mut found = false;
    walk_op_fields(
        &mut op,
        &mut OpFn(|op: &mut Op| {
            if let Op::AggregateOp(_) = op {
                found = true;
            }
        }),
    );
    found
}

pub(super) fn sort_exprs_for_sort_keys(keys: &SortKeys) -> Vec<SortExpr> {
    keys.iter()
        .map(|k| SortExpr {
            key: Some(new_this_path(&k.path)),
            order: k.order,
            nulls: nulls_max(k.order, true),
        })
        .collect()
}
