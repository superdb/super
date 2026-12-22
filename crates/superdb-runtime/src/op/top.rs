//! The top operator (Go's `runtime/op/top.go`).

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use superdb_vector::Any;
use superdb_vector::vbuild::DynamicBuilder;

use crate::context::Context;
use crate::error::Result;
use crate::expr::sortcmp::{Comparator, SortExpr, SortKeys};
use crate::op::sort::{gather, new_comparator, sort_stably, unwrap_dynamic};
use crate::vio::{BoxPuller, Puller};

/// Returns the first `limit` values of each stream in the order of its
/// sort expressions (Go's `Top`).  It evaluates the sort keys a vector at
/// a time and keeps references to the rows that may be among the first
/// `limit`.  When the vectors those rows belong to hold more than
/// 4*`limit` rows, it copies the rows it keeps into a vector of their own
/// so the others can be freed.  The order of values whose sort keys are
/// equal is the order in which they were received.
pub struct Top {
    rctx: Arc<Context>,
    parent: BoxPuller,
    limit: usize,
    /// The sort expressions, until the comparator is made.
    exprs: Option<Vec<SortExpr>>,
    guess_reverse: bool,

    cmp: Option<Comparator>,
    eos: bool,
    /// The first `limit` rows merged so far, in order.
    rows: Vec<TopRow>,
    /// Rows not yet merged into `rows`.
    candidates: Vec<TopRow>,
    /// The number of rows in the vectors that `rows` and `candidates`
    /// refer to (an upper bound).
    pinned: usize,
}

/// A row of a vector received by Top (Go's `topRow`).
#[derive(Clone)]
struct TopRow {
    batch: Arc<TopBatch>,
    slot: u32,
}

struct TopBatch {
    vec: Any,
    keys: SortKeys,
}

impl Top {
    /// Go's `NewTop`.  `limit` must be positive (the compiler checks).
    pub fn new(
        rctx: &Arc<Context>,
        parent: BoxPuller,
        limit: usize,
        exprs: Vec<SortExpr>,
        guess_reverse: bool,
    ) -> Top {
        assert!(limit > 0, "top limit must be positive");
        Top {
            rctx: rctx.clone(),
            parent,
            limit,
            exprs: Some(exprs),
            guess_reverse,
            cmp: None,
            eos: false,
            rows: Vec::new(),
            candidates: Vec::new(),
            pinned: 0,
        }
    }

    fn consume(&mut self, vec: Any) {
        let vec = unwrap_dynamic(vec);
        if self.cmp.is_none() {
            let exprs = self.exprs.take().unwrap_or_default();
            self.cmp = Some(new_comparator(&self.rctx, exprs, &vec, self.guess_reverse));
        }
        let keys = self.cmp.as_mut().unwrap().eval(&vec);
        let n = vec.len();
        let batch = Arc::new(TopBatch { vec, keys });
        let mut kept = false;
        for slot in 0..n {
            let row = TopRow {
                batch: batch.clone(),
                slot,
            };
            if self.rows.len() == self.limit
                && compare(self.cmp(), &row, &self.rows[self.limit - 1]).is_ge()
            {
                continue;
            }
            self.candidates.push(row);
            kept = true;
            if self.candidates.len() == self.limit {
                self.merge();
            }
        }
        if kept {
            self.pinned += n as usize;
        }
        // Go's 4*limit overflows for a limit near the int64 maximum, which
        // then compacts after every vector.
        if self.pinned > self.limit.saturating_mul(4) {
            self.merge();
            self.compact();
        }
    }

    fn cmp(&self) -> &Comparator {
        self.cmp.as_ref().unwrap()
    }

    /// Sorts the candidates and merges them into the rows, keeping the
    /// first `limit` (Go's `merge`).  A row precedes a candidate with
    /// equal sort keys since it was received first.
    fn merge(&mut self) {
        if self.candidates.is_empty() {
            return;
        }
        let cmp = self.cmp.as_ref().unwrap();
        let mut candidates = std::mem::take(&mut self.candidates);
        let mut last: *const TopBatch = std::ptr::null();
        let total = SortKeys::total_order(candidates.iter().filter_map(|r| {
            let p = Arc::as_ptr(&r.batch);
            (p != std::mem::replace(&mut last, p)).then_some(&r.batch.keys)
        }));
        sort_stably(&mut candidates, total, |a, b| compare(cmp, a, b));
        let rows = std::mem::take(&mut self.rows);
        let n = self.limit.min(rows.len() + candidates.len());
        let mut merged = Vec::with_capacity(n);
        let mut rows = rows.into_iter().peekable();
        let mut candidates = candidates.into_iter().peekable();
        while merged.len() < n {
            let take_row = match (rows.peek(), candidates.peek()) {
                (Some(r), Some(c)) => compare(cmp, r, c).is_le(),
                (Some(_), None) => true,
                _ => false,
            };
            let next = if take_row {
                rows.next()
            } else {
                candidates.next()
            };
            merged.push(next.unwrap());
        }
        self.rows = merged;
    }

    /// Copies the rows into a vector of their own (Go's `compact`), a
    /// vector at a time.
    fn compact(&mut self) {
        if self.rows.is_empty() {
            self.pinned = 0;
            return;
        }
        let mut b = DynamicBuilder::new();
        b.write(&self.gather());
        let vec = b.build();
        let keys = self.cmp.as_mut().unwrap().eval(&vec);
        let batch = Arc::new(TopBatch { vec, keys });
        for (i, row) in self.rows.iter_mut().enumerate() {
            *row = TopRow {
                batch: batch.clone(),
                slot: i as u32,
            };
        }
        self.pinned = self.rows.len();
    }

    /// The values of the rows, in order, as one vector.
    fn gather(&self) -> Any {
        let mut tag_of: HashMap<*const TopBatch, u32> = HashMap::new();
        let mut vecs: Vec<&Any> = Vec::new();
        let rows: Vec<(u32, u32)> = self
            .rows
            .iter()
            .map(|row| {
                let tag = *tag_of.entry(Arc::as_ptr(&row.batch)).or_insert_with(|| {
                    vecs.push(&row.batch.vec);
                    (vecs.len() - 1) as u32
                });
                (tag, row.slot)
            })
            .collect();
        gather(&vecs, &rows)
    }

    /// Returns a vector of the rows and resets them (Go's `result`).
    fn result(&mut self) -> Any {
        let out = self.gather();
        self.rows.clear();
        out
    }
}

fn compare(cmp: &Comparator, a: &TopRow, b: &TopRow) -> Ordering {
    cmp.compare(&a.batch.keys, a.slot, &b.batch.keys, b.slot)
}

impl Puller for Top {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if self.eos {
            self.eos = false;
            return Ok(None);
        }
        loop {
            self.rctx.err()?;
            let Some(vec) = self.parent.pull(done)? else {
                self.merge();
                self.pinned = 0;
                if done || self.rows.is_empty() {
                    self.rows.clear();
                    return Ok(None);
                }
                self.eos = true;
                return Ok(Some(self.result()));
            };
            if !vec.is_empty() {
                self.consume(vec);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering as AtomicOrdering;

    use superdb_dag::{ChainElem, Nulls, Which};

    use super::*;
    use crate::expr::This;
    use crate::expr::dot::new_dotted_expr;
    use crate::op::sort::Sort;
    use crate::op::testing::{Streams, drain, ints, rctx};

    fn sup(p: &mut dyn Puller) -> Vec<String> {
        let mut f = superdb::sup::Formatter::new();
        let mut out = Vec::new();
        while let Some(vec) = p.pull(false).unwrap() {
            for v in superdb_vector::to_values(&vec).unwrap() {
                out.push(f.format(&v));
            }
        }
        out
    }

    fn key(rctx: &Arc<Context>, o: Which, nulls: Nulls) -> Vec<SortExpr> {
        let chain = vec![ChainElem {
            id: "k".into(),
            noneish: false,
            nullish: false,
        }];
        vec![SortExpr::new(new_dotted_expr(rctx, &chain), o, nulls)]
    }

    /// Go's TestTop: Top returns the first limit values as a stable sort
    /// would for values with many equal keys of several types, received
    /// in vectors of varied lengths.
    #[test]
    fn top_is_a_stable_sort_prefix() {
        let sctx = superdb::Context::new();
        let mut seed = 1u64;
        let mut rand = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut vals = Vec::new();
        for i in 0..2000 {
            let k = match rand(10) {
                0 => "null".to_string(),
                1 => format!("\"s{}\"", rand(10)),
                _ => rand(100).to_string(),
            };
            vals.push(format!("{{k:{k},seq:{i}}}"));
        }
        let mut vecs = Vec::new();
        let mut rest = &vals[..];
        while !rest.is_empty() {
            let n = (1 + rand(50) as usize).min(rest.len());
            let text = rest[..n].join("\n");
            let values: Vec<superdb::Value> = superdb::sup::Reader::new(&sctx, text.as_bytes())
                .collect::<std::result::Result<_, _>>()
                .unwrap();
            vecs.push(superdb_vector::from_values(&sctx, &values).unwrap());
            rest = &rest[n..];
        }
        for limit in [1, 2, 7, 100, 999, 5000] {
            for o in [Which::Asc, Which::Desc] {
                for nulls in [Nulls::First, Nulls::Last] {
                    let rctx = rctx();
                    let parent = Streams::boxed(vec![vecs.clone()]);
                    let mut sort = Sort::new(&rctx, parent, key(&rctx, o, nulls), false);
                    let mut want = sup(&mut sort);
                    want.truncate(limit);
                    let parent = Streams::boxed(vec![vecs.clone()]);
                    let mut top = Top::new(&rctx, parent, limit, key(&rctx, o, nulls), false);
                    assert_eq!(sup(&mut top), want, "limit={limit} {o:?} {nulls:?}");
                }
            }
        }
    }

    fn top(parent: BoxPuller, limit: usize) -> Top {
        let rctx = rctx();
        let exprs = vec![SortExpr::new(Box::new(This), Which::Asc, Nulls::Last)];
        Top::new(&rctx, parent, limit, exprs, false)
    }

    #[test]
    fn streams() {
        let parent = Streams::boxed(vec![
            vec![ints(&[3, 1]), ints(&[]), ints(&[2, 0])],
            vec![],
            vec![ints(&[5, 4])],
        ]);
        let mut t = top(parent, 3);
        assert_eq!(drain(&mut t).unwrap(), [0, 1, 2]);
        assert_eq!(drain(&mut t).unwrap(), Vec::<i64>::new());
        assert_eq!(drain(&mut t).unwrap(), [4, 5]);
        assert_eq!(drain(&mut t).unwrap(), Vec::<i64>::new());
    }

    #[test]
    fn done() {
        let (parent, log) = Streams::new(vec![vec![ints(&[3, 1])], vec![ints(&[2, 0])]]);
        let mut t = top(Box::new(parent), 1);
        assert!(t.pull(true).unwrap().is_none());
        assert_eq!(log.dones.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(drain(&mut t).unwrap(), [0]);
    }

    /// Top copies the rows it keeps once the vectors it refers to hold
    /// more than 4*limit rows, so it doesn't hold its whole input.
    #[test]
    fn compacts() {
        let vecs: Vec<Any> = (0..100).map(|i| ints(&[i, 1000 - i, 500])).collect();
        let mut t = top(Streams::boxed(vec![vecs]), 2);
        let first = t.parent.pull(false).unwrap().unwrap();
        t.consume(first);
        for _ in 0..99 {
            let vec = t.parent.pull(false).unwrap().unwrap();
            t.consume(vec);
            assert!(t.pinned <= 4 * 2 + 3, "pinned {}", t.pinned);
        }
        assert_eq!(drain(&mut t).unwrap(), [0, 1]);
    }

    /// A limit near the int64 maximum keeps every row without overflow.
    #[test]
    fn huge_limit() {
        let vecs: Vec<Any> = (0..50).map(|i| ints(&[100 - i, i])).collect();
        let mut t = top(Streams::boxed(vec![vecs]), i64::MAX as usize);
        let mut want: Vec<i64> = (0..50).flat_map(|i| [100 - i, i]).collect();
        want.sort();
        assert_eq!(drain(&mut t).unwrap(), want);
    }

    /// Top takes a vector that wraps a Dynamic, which expressions can't
    /// evaluate (it panicked).
    #[test]
    fn wrapped_dynamic() {
        let rctx = rctx();
        let mut b = superdb_vector::DynamicValueBuilder::new();
        for v in [
            superdb::Value::Int64(3),
            superdb::Value::String("a".into()),
            superdb::Value::Int64(1),
        ] {
            b.write_value(&rctx.sctx, &v);
        }
        let d = b.build(&rctx.sctx);
        let view: Any = superdb_vector::View::new(d, vec![2, 1, 0]).into();
        let exprs = vec![SortExpr::new(Box::new(This), Which::Asc, Nulls::Last)];
        let mut t = Top::new(&rctx, Streams::boxed(vec![vec![view]]), 2, exprs, false);
        let out = t.pull(false).unwrap().unwrap();
        assert_eq!(
            superdb_vector::to_values(&out).unwrap(),
            [superdb::Value::Int64(1), superdb::Value::Int64(3)]
        );
    }
}
