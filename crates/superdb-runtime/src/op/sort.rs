//! The sort operator (Go's `runtime/op/sort.go`, which runs the sam
//! package's `runtime/sam/op/sort/sort.go` on materialized values).
//!
//! Like Go's, it holds up to [`MEM_MAX_BYTES`] of values in memory and
//! sorts any more with an external merge sort ([`MergeSort`]).  It
//! evaluates the sort keys a vector at a time and compares them with the
//! vector runtime's [`Comparator`], which orders values as Go's sam
//! comparator does.
//!
//! Go's sort runs on a goroutine of its own and, told done, reads the
//! rest of its input and discards it.  This one runs on the puller's
//! thread and passes done upstream, which gives the same output.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use superdb_dag::{ChainElem, Nulls, Which};
use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::vbuild::DynamicBuilder;
use superdb_vector::{Any, Dynamic, Empty, pick, stitch_vec, type_at, type_at_is_dynamic};

use crate::context::Context;
use crate::error::Result;
use crate::expr::coerce::{is_float, is_integer};
use crate::expr::dot::new_dotted_expr;
use crate::expr::sortcmp::{Comparator, SortExpr, SortKeys};
use crate::op::spill::{MergeSort, chunk_bytes, chunk_rows};
use crate::vio::{BoxPuller, Puller};

/// The most bytes of values that a sort holds in memory before it spills
/// to disk (Go's `MemMaxBytes`), read when a sort is made.  Go's `super`
/// command sets it from its `-sortmem` flag (by default, an eighth of the
/// system's memory, from 128 MiB to 1 GiB).
pub static MEM_MAX_BYTES: AtomicUsize = AtomicUsize::new(128 * 1024 * 1024);

/// Sorts each stream of its input (Go's `Sort`).  Values whose sort keys
/// are equal keep the order in which they arrived.
pub struct Sort {
    rctx: Arc<Context>,
    parent: BoxPuller,
    /// The sort expressions, until the comparator is made.
    exprs: Option<Vec<SortExpr>>,
    guess_reverse: bool,
    /// [`MEM_MAX_BYTES`] when the sort was made.
    mem_max: usize,
    /// Made from the first value when the sort has no sort expressions,
    /// and kept for every later stream, as Go does.
    cmp: Option<Comparator>,
    /// The values of the stream held in memory: each vector received,
    /// as it came, and its sort keys.
    batches: Vec<Batch>,
    /// The (batch, slot) of each value of `batches`, in sorted order once
    /// they're sorted.
    rows: Vec<(u32, u32)>,
    /// The bytes of the vectors in `batches`, of their sort keys, and of
    /// `rows`.
    nbytes: usize,
    spiller: Option<MergeSort>,
    /// Where the spiller writes its runs.
    spill_dir: std::path::PathBuf,
    /// The values held in memory are sorted and going out, from row
    /// `out_pos` on.
    sorted: bool,
    out_pos: usize,
    /// The values are sorted and the spiller is merging them.
    merging: bool,
}

struct Batch {
    vec: Any,
    keys: SortKeys,
}

impl Sort {
    /// Go's `NewSort`.  With no `exprs`, the sort key is guessed from the
    /// first value (see [`guess_sort_key`]) and sorted in descending
    /// order if `guess_reverse`.
    pub fn new(
        rctx: &Arc<Context>,
        parent: BoxPuller,
        exprs: Vec<SortExpr>,
        guess_reverse: bool,
    ) -> Sort {
        Sort {
            rctx: rctx.clone(),
            parent,
            exprs: Some(exprs),
            guess_reverse,
            // WebAssembly has no files to spill to (and std has no temp
            // dir there), so the sort holds everything in memory.
            mem_max: if cfg!(target_family = "wasm") {
                usize::MAX
            } else {
                MEM_MAX_BYTES.load(AtomicOrdering::Relaxed)
            },
            cmp: None,
            batches: Vec::new(),
            rows: Vec::new(),
            nbytes: 0,
            spiller: None,
            spill_dir: if cfg!(target_family = "wasm") {
                std::path::PathBuf::new()
            } else {
                std::env::temp_dir()
            },
            sorted: false,
            out_pos: 0,
            merging: false,
        }
    }

    fn reset(&mut self) {
        self.sorted = false;
        self.out_pos = 0;
        self.batches.clear();
        self.rows.clear();
        self.nbytes = 0;
        self.spiller = None;
        self.merging = false;
    }

    /// Holds `vec`, which isn't empty, and its sort keys (Go's `append`,
    /// which copies the values; this keeps the vector as it came).
    fn append(&mut self, vec: Any) {
        let vec = unwrap_dynamic(vec);
        if self.cmp.is_none() {
            let exprs = self.exprs.take().unwrap_or_default();
            self.cmp = Some(new_comparator(&self.rctx, exprs, &vec, self.guess_reverse));
        }
        let keys = self.cmp.as_mut().unwrap().eval(&vec);
        // The vector's memory, the copies of its keys and its rows count
        // toward the limit (Go counts only the values' bodies, and keys of
        // short strings can take more memory than their values).
        self.nbytes +=
            vec.heap_size() + keys.mem_size() + vec.len() as usize * size_of::<(u32, u32)>();
        let n = self.batches.len() as u32;
        self.rows.extend((0..vec.len()).map(|slot| (n, slot)));
        self.batches.push(Batch { vec, keys });
    }

    /// Sorts the rows held in memory, stably.
    fn sort_rows(&mut self) {
        let cmp = self.cmp.as_ref().unwrap();
        let batches = &self.batches;
        let total = SortKeys::total_order(batches.iter().map(|b| &b.keys));
        if total && let Some(prefixer) = cmp.prefixer(batches.iter().map(|b| &b.keys)) {
            // Most comparisons are of the prefixes held with the rows, each
            // row a (prefix, rank and batch, slot) of 16 bytes.
            assert!(batches.len() < 1 << 30, "too many vectors held");
            let mut rows: Vec<(u64, u32, u32)> = self
                .rows
                .iter()
                .map(|&(b, slot)| {
                    let p = prefixer.prefix(&batches[b as usize].keys, slot);
                    (p.bits(), u32::from(p.rank()) << 30 | b, slot)
                })
                .collect();
            const BATCH: u32 = (1 << 30) - 1;
            rows.sort_by(|a, b| {
                (a.1 >> 30, a.0).cmp(&(b.1 >> 30, b.0)).then_with(|| {
                    cmp.compare_prefixed(
                        &prefixer,
                        &batches[(a.1 & BATCH) as usize].keys,
                        a.2,
                        &batches[(b.1 & BATCH) as usize].keys,
                        b.2,
                    )
                })
            });
            for (row, (_, b, slot)) in self.rows.iter_mut().zip(rows) {
                *row = (b & BATCH, slot);
            }
            return;
        }
        sort_stably(&mut self.rows, total, |a, b| {
            cmp.compare(
                &batches[a.0 as usize].keys,
                a.1,
                &batches[b.0 as usize].keys,
                b.1,
            )
        });
    }

    /// Sorts the values held in memory and writes them to a run of the
    /// spiller (Go's `MergeSort.Spill`).
    fn spill(&mut self) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        self.rctx.err()?;
        self.sort_rows();
        if self.spiller.is_none() {
            self.spiller = Some(MergeSort::new(
                &self.rctx,
                chunk_bytes(self.mem_max),
                self.spill_dir.clone(),
            ));
        }
        let sorted = self.gather_sorted();
        let row_bytes = self.nbytes / self.rows.len();
        self.batches.clear();
        self.rows.clear();
        self.nbytes = 0;
        self.spiller.as_mut().unwrap().write_run(&sorted, row_bytes)
    }

    /// The values held in memory in the order of the rows, as one vector.
    fn gather_sorted(&self) -> Any {
        let vecs: Vec<&Any> = self.batches.iter().map(|b| &b.vec).collect();
        gather(&vecs, &self.rows)
    }

    /// Returns the next vector of the values held in memory in sorted
    /// order, sorting them first, or `None` once all have been returned.
    /// The values go out a chunk at a time (as from a merge; see
    /// [`chunk_rows`]), each a gather from the vectors held, so the
    /// operators after the sort needn't take them all at once.
    fn next_sorted(&mut self) -> Option<Any> {
        if self.rows.is_empty() {
            // No values came, so there may be no comparator.
            self.reset();
            return None;
        }
        if !self.sorted {
            self.sort_rows();
            self.sorted = true;
            self.out_pos = 0;
        }
        let n = self.rows.len();
        if self.out_pos >= n {
            self.reset();
            return None;
        }
        let row_bytes = self.nbytes / n;
        let end = (self.out_pos + chunk_rows(chunk_bytes(self.mem_max), row_bytes)).min(n);
        let vecs: Vec<&Any> = self.batches.iter().map(|b| &b.vec).collect();
        let out = gather(&vecs, &self.rows[self.out_pos..end]);
        self.out_pos = end;
        Some(out)
    }

    /// Returns the next vector merged from the spilled runs, or EOS once
    /// they're all merged.
    fn next_merged(&mut self) -> Result<Option<Any>> {
        let spiller = self.spiller.as_mut().unwrap();
        let cmp = self.cmp.as_mut().unwrap();
        match spiller.next(cmp) {
            Ok(Some(vec)) => Ok(Some(vec)),
            res => {
                self.reset();
                res
            }
        }
    }
}

impl Puller for Sort {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if self.merging || self.sorted {
            if done {
                self.reset();
                return Ok(None);
            }
            self.rctx.err()?;
            if self.sorted {
                return Ok(self.next_sorted());
            }
            return self.next_merged();
        }
        if done {
            self.reset();
            self.parent.pull(true)?;
            return Ok(None);
        }
        loop {
            // On an error, keep what's been read, as Go does, so the next
            // pull continues the stream.
            let Some(vec) = self.parent.pull(false)? else {
                break;
            };
            if vec.is_empty() {
                continue;
            }
            self.append(vec);
            if self.nbytes >= self.mem_max
                && let Err(err) = self.spill()
            {
                self.reset();
                return Err(err);
            }
        }
        if self.spiller.is_none() {
            return Ok(self.next_sorted());
        }
        let res = self.spill().and_then(|()| {
            let spiller = self.spiller.as_mut().unwrap();
            spiller.start_merge(self.cmp.as_mut().unwrap())
        });
        if let Err(err) = res {
            self.reset();
            return Err(err);
        }
        self.merging = true;
        self.next_merged()
    }
}

/// The values at `rows`, each a (vector, slot) of `vecs`, in the order of
/// `rows`, as one vector: a pick of each vector a row is in and, if
/// there's more than one, a Dynamic of the picks.  The values aren't
/// copied: the result is views of `vecs`.
pub(crate) fn gather(vecs: &[&Any], rows: &[(u32, u32)]) -> Any {
    let mut tag_of = vec![u32::MAX; vecs.len()];
    let mut used: Vec<usize> = Vec::new();
    let mut indexes: Vec<Vec<u32>> = Vec::new();
    let mut tags = Vec::with_capacity(rows.len());
    for &(vec, slot) in rows {
        let t = &mut tag_of[vec as usize];
        if *t == u32::MAX {
            *t = used.len() as u32;
            used.push(vec as usize);
            indexes.push(Vec::new());
        }
        tags.push(*t);
        indexes[*t as usize].push(slot);
    }
    let mut picks: Vec<Any> = used
        .iter()
        .zip(&indexes)
        .map(|(&v, index)| pick(vecs[v], index))
        .collect();
    if picks.len() == 1 {
        return picks.pop().unwrap();
    }
    if picks.is_empty() {
        return Empty::new(Type::NULL).into();
    }
    stitch_vec(&Dynamic::new(tags, picks).into())
}

/// `vec`, or, if it wraps a Dynamic (a view, constant or no-rip wrapper
/// of one, which expressions can't evaluate), its values built into a
/// Dynamic.
pub(crate) fn unwrap_dynamic(vec: Any) -> Any {
    if matches!(vec, Any::Dynamic(_)) || !type_at_is_dynamic(&vec) {
        return vec;
    }
    let mut b = DynamicBuilder::new();
    b.write(&vec);
    b.build()
}

/// Sorts `rows` stably by `cmp`.  If their sort keys are in a `total`
/// order (see [`SortKeys::total_order`]), any stable sort gives the same
/// order, so Rust's is used; otherwise Go's algorithm ([`stable_sort`])
/// gives Go's order.
pub(crate) fn sort_stably<T>(
    rows: &mut [T],
    total: bool,
    cmp: impl Fn(&T, &T) -> std::cmp::Ordering,
) {
    if total {
        rows.sort_by(cmp);
    } else {
        stable_sort(rows, |a, b| cmp(a, b).is_lt());
    }
}

/// Sorts `data` stably by `less` as Go's `sort.SliceStable` and
/// `slices.SortStableFunc` do: insertion sorts of blocks of 20, then
/// merges with SymMerge.  Comparisons of numbers of different types
/// aren't transitive (an int64 and a float64 compare as float64s), so the
/// order of such values depends on the algorithm, and this one gives
/// Go's.  It makes O(n log n) comparisons and O(n log² n) swaps.
pub(crate) fn stable_sort<T>(data: &mut [T], mut less: impl FnMut(&T, &T) -> bool) {
    const BLOCK: usize = 20;
    let n = data.len();
    let (mut a, mut b) = (0, BLOCK);
    while b <= n {
        insertion_sort(data, a, b, &mut less);
        a = b;
        b += BLOCK;
    }
    insertion_sort(data, a, n, &mut less);
    let mut block = BLOCK;
    while block < n {
        (a, b) = (0, 2 * block);
        while b <= n {
            sym_merge(data, a, a + block, b, &mut less);
            a = b;
            b += 2 * block;
        }
        if a + block < n {
            sym_merge(data, a, a + block, n, &mut less);
        }
        block *= 2;
    }
}

/// Go's `insertionSort`.
fn insertion_sort<T>(data: &mut [T], a: usize, b: usize, less: &mut impl FnMut(&T, &T) -> bool) {
    for i in a + 1..b {
        let mut j = i;
        while j > a && less(&data[j], &data[j - 1]) {
            data.swap(j, j - 1);
            j -= 1;
        }
    }
}

/// Go's `symMerge`: merges the sorted `data[a..m]` and `data[m..b]`
/// (Kim and Kutzner's SymMerge).  It recurses O(log n) deep.
fn sym_merge<T>(
    data: &mut [T],
    a: usize,
    m: usize,
    b: usize,
    less: &mut impl FnMut(&T, &T) -> bool,
) {
    if m - a == 1 {
        // The lowest i in m..b such that data[i] >= data[a].
        let (mut i, mut j) = (m, b);
        while i < j {
            let h = (i + j) / 2;
            if less(&data[h], &data[a]) {
                i = h + 1;
            } else {
                j = h;
            }
        }
        for k in a..i - 1 {
            data.swap(k, k + 1);
        }
        return;
    }
    if b - m == 1 {
        // The lowest i in a..m such that data[i] > data[m].
        let (mut i, mut j) = (a, m);
        while i < j {
            let h = (i + j) / 2;
            if !less(&data[m], &data[h]) {
                i = h + 1;
            } else {
                j = h;
            }
        }
        let mut k = m;
        while k > i {
            data.swap(k, k - 1);
            k -= 1;
        }
        return;
    }
    let mid = (a + b) / 2;
    let n = mid + m;
    let (mut start, mut r) = if m > mid { (n - b, mid) } else { (a, m) };
    let p = n - 1;
    while start < r {
        let c = (start + r) / 2;
        if !less(&data[p - c], &data[c]) {
            start = c + 1;
        } else {
            r = c;
        }
    }
    let end = n - start;
    if start < m && m < end {
        // Go's rotate, which is a rotation of data[start..end] left by
        // m-start.
        data[start..end].rotate_left(m - start);
    }
    if a < start && start < mid {
        sym_merge(data, a, start, mid, less);
    }
    if mid < end && end < b {
        sym_merge(data, mid, end, b, less);
    }
}

/// Returns a comparator for `exprs` or, if there are none, for a sort key
/// guessed from the first value of `vec` (Go's `NewComparator` in
/// `runtime/sam/op/sort` and `Top.newComparator`).
pub(crate) fn new_comparator(
    rctx: &Arc<Context>,
    mut exprs: Vec<SortExpr>,
    vec: &Any,
    guess_reverse: bool,
) -> Comparator {
    if exprs.is_empty() {
        // The type of the first value, as Go's ValueAt gives it (a vector
        // that wraps a Dynamic, e.g., a View, has no type of its own).
        let typ = type_at(vec, 0);
        let chain: Vec<ChainElem> = guess_sort_key(&typ)
            .into_iter()
            .map(|id| ChainElem {
                id,
                noneish: false,
                nullish: false,
            })
            .collect();
        let order = if guess_reverse {
            Which::Desc
        } else {
            Which::Asc
        };
        let e = new_dotted_expr(rctx, &chain);
        exprs = vec![SortExpr::new(e, order, Nulls::Last)];
    }
    Comparator::new(rctx, exprs)
}

/// Guesses the sort key of values of type `typ` (Go's `GuessSortKey`):
/// for a record, the first integer field, else the first float field,
/// else the first field that isn't a timestamp, looking into records
/// depth first, else `ts`.  An empty path (`this`) for other values.
pub fn guess_sort_key(typ: &Type) -> Vec<String> {
    let TypeView::Record(_) = view(typ.under()) else {
        return Vec::new();
    };
    let typ = typ.under();
    let preds: [&dyn Fn(u32) -> bool; 3] = [&|id| is_integer(id), &|id| is_float(id), &|id| {
        id != Type::TIMESTAMP.id()
    }];
    for pred in preds {
        if let Some(mut path) = first_matching_field(typ, pred) {
            path.reverse();
            return path;
        }
    }
    vec!["ts".to_string()]
}

/// Go's `firstMatchingField`: the path, reversed, of the first field of
/// record type `typ`, depth first, whose type ID satisfies `pred`.
fn first_matching_field(typ: &Type, pred: &dyn Fn(u32) -> bool) -> Option<Vec<String>> {
    // Records nest as deeply as types do.
    superdb_vector::stack::grow(|| {
        let TypeView::Record(fields) = view(typ) else {
            return None;
        };
        for f in fields {
            if pred(f.ty.id()) {
                return Some(vec![f.name.clone()]);
            }
            let under = f.ty.under();
            if let TypeView::Record(_) = view(under)
                && let Some(mut path) = first_matching_field(under, pred)
            {
                path.push(f.name.clone());
                return Some(path);
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use superdb_vector::{Any, DynamicValueBuilder, pick};

    use super::*;
    use crate::expr::This;
    use crate::op::testing::{Failing, Streams, drain, int_values, ints, rctx};

    fn sort(parent: BoxPuller, order: Which) -> Sort {
        let rctx = rctx();
        let exprs = vec![SortExpr::new(Box::new(This), order, Nulls::Last)];
        Sort::new(&rctx, parent, exprs, false)
    }

    /// The vectors of `vals`, in pieces of `n`.
    fn pieces(vals: &[i64], n: usize) -> Vec<Any> {
        vals.chunks(n).map(ints).collect()
    }

    /// Pseudo-random values in 0..`m`.
    fn random(n: usize, m: u64, mut seed: u64) -> Vec<i64> {
        (0..n)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed % m) as i64
            })
            .collect()
    }

    #[test]
    fn sorts_each_stream() {
        let parent = Streams::boxed(vec![
            vec![ints(&[3, 1]), ints(&[]), ints(&[2])],
            vec![],
            vec![ints(&[5, 4])],
        ]);
        let mut s = sort(parent, Which::Asc);
        assert_eq!(drain(&mut s).unwrap(), [1, 2, 3]);
        assert_eq!(drain(&mut s).unwrap(), Vec::<i64>::new());
        assert_eq!(drain(&mut s).unwrap(), [4, 5]);
        assert_eq!(drain(&mut s).unwrap(), Vec::<i64>::new());
    }

    /// Types of different contexts may have the same ID, and the same type
    /// may have different IDs.
    #[test]
    fn sorts_types_of_different_contexts() {
        use crate::expr::merge::tests::{sups, vec_of};
        let (a, b) = (rctx(), rctx());
        let arrays = vec_of(&a.sctx, &["[3]", "[1]"]);
        let errs = vec_of(&b.sctx, &["error(\"y\")", "error(\"x\")"]);
        let more = vec_of(&b.sctx, &["[2]", "[0]"]);
        assert_eq!(arrays.typ().id(), errs.typ().id());
        assert_ne!(arrays.typ().id(), more.typ().id());
        let mut s = sort(Streams::boxed(vec![vec![errs, arrays, more]]), Which::Asc);
        let mut out = Vec::new();
        while let Some(vec) = s.pull(false).unwrap() {
            out.extend(sups(&vec));
        }
        let want = ["[0]", "[1]", "[2]", "[3]", "error(\"x\")", "error(\"y\")"];
        assert_eq!(out, want);
    }

    #[test]
    fn done_passes_upstream() {
        let (parent, log) = Streams::new(vec![vec![ints(&[3, 1])], vec![ints(&[2, 0])]]);
        let mut s = sort(Box::new(parent), Which::Desc);
        assert!(s.pull(true).unwrap().is_none());
        assert_eq!(log.dones.load(Ordering::SeqCst), 1);
        assert_eq!(drain(&mut s).unwrap(), [2, 0]);
    }

    #[test]
    fn error_keeps_the_stream() {
        let parent = Failing {
            vec: ints(&[2, 1]),
            n: 2,
            on_done: false,
        };
        let mut s = sort(Box::new(parent), Which::Asc);
        assert_eq!(s.pull(false).unwrap_err().to_string(), "failed");
        assert_eq!(s.rows.len(), 4);
    }

    /// A sort that holds at most `mem_max` bytes of values in memory.
    fn spilling(parent: BoxPuller, order: Which, mem_max: usize) -> Sort {
        let mut s = sort(parent, order);
        s.mem_max = mem_max;
        s
    }

    #[test]
    fn spills() {
        for (n, piece, mem_max) in [(1000, 7, 1), (5000, 100, 300), (3000, 1, 1000)] {
            let vals = random(n, 50, n as u64);
            for order in [Which::Asc, Which::Desc] {
                let parent = Streams::boxed(vec![pieces(&vals, piece), pieces(&vals, piece)]);
                let mut s = spilling(parent, order, mem_max);
                let mut want = vals.clone();
                want.sort();
                if order == Which::Desc {
                    want.reverse();
                }
                assert_eq!(drain(&mut s).unwrap(), want);
                assert!(s.spiller.is_none());
                assert_eq!(drain(&mut s).unwrap(), want, "second stream");
            }
        }
    }

    #[test]
    fn spills_stably() {
        // Records {k,seq} sorted by k keep seq in order.
        let sctx = superdb::Context::new();
        let keys = random(3000, 10, 9);
        let vecs: Vec<Any> = keys
            .chunks(13)
            .enumerate()
            .map(|(c, chunk)| {
                let mut b = DynamicValueBuilder::new();
                for (i, &k) in chunk.iter().enumerate() {
                    let v = superdb::Value::Record(vec![
                        ("k".into(), superdb::Value::Int64(k)),
                        ("seq".into(), superdb::Value::Int64((c * 13 + i) as i64)),
                    ]);
                    b.write_value(&sctx, &v);
                }
                b.build(&sctx)
            })
            .collect();
        let rctx = rctx();
        let chain = vec![ChainElem {
            id: "k".into(),
            noneish: false,
            nullish: false,
        }];
        let key = new_dotted_expr(&rctx, &chain);
        let exprs = vec![SortExpr::new(key, Which::Desc, Nulls::Last)];
        let mut s = Sort::new(&rctx, Streams::boxed(vec![vecs]), exprs, false);
        s.mem_max = 500;
        let mut got = Vec::new();
        while let Some(vec) = s.pull(false).unwrap() {
            for v in superdb_vector::to_values(&vec).unwrap() {
                let superdb::Value::Record(fields) = &v else {
                    panic!("not a record");
                };
                let int = |v: &superdb::Value| match v {
                    superdb::Value::Int64(i) => *i,
                    v => panic!("not an int64: {v:?}"),
                };
                got.push((int(&fields[0].1), int(&fields[1].1)));
            }
        }
        let mut want: Vec<(i64, i64)> = keys
            .iter()
            .enumerate()
            .map(|(i, &k)| (k, i as i64))
            .collect();
        want.sort_by_key(|a| std::cmp::Reverse(a.0));
        assert_eq!(got, want);
    }

    /// The files of the runs have no names, so they can't be left
    /// behind, however the process ends.
    #[test]
    fn spill_files_have_no_names() {
        let dir = std::env::temp_dir().join(format!(
            "super-sort-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let vals = random(2000, 100, 3);
        let parent = Streams::boxed(vec![pieces(&vals, 10), pieces(&vals, 10)]);
        let mut s = spilling(parent, Which::Asc, 100);
        s.spill_dir = dir.clone();
        let first = s.pull(false).unwrap().unwrap();
        assert!(!first.is_empty());
        assert!(s.spiller.as_ref().unwrap().nruns() > 1);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        assert!(s.pull(true).unwrap().is_none());
        // The next stream spills afresh.
        let mut want = vals.clone();
        want.sort();
        let mut got = int_values(&s.pull(false).unwrap().unwrap());
        got.extend(drain(&mut s).unwrap());
        assert_eq!(got, want);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir(&dir).unwrap();
    }

    /// A canceled query stops spilling.
    #[test]
    fn spill_stops_when_canceled() {
        let vals = random(5000, 100, 3);
        let parent = Streams::boxed(vec![pieces(&vals, 10)]);
        let mut s = spilling(parent, Which::Asc, 100);
        s.rctx.cancel();
        assert!(s.pull(false).is_err());
    }

    #[test]
    fn picks_from_result() {
        let vals: Vec<i64> = (0..100).map(|i| (i * 37) % 11).collect();
        let mut s = sort(Streams::boxed(vec![pieces(&vals, 7)]), Which::Desc);
        let out = s.pull(false).unwrap().unwrap();
        let mut want = vals.clone();
        want.sort_by(|a, b| b.cmp(a));
        assert_eq!(int_values(&out), want);
        let index: Vec<u32> = (90..100).collect();
        assert_eq!(int_values(&pick(&out, &index)), want[90..]);
    }

    /// Go's stable sort agrees with Rust's for a consistent order.
    #[test]
    fn stable_sort_is_stable() {
        for n in [0, 1, 2, 19, 20, 21, 40, 41, 99, 1000, 4321] {
            for m in [1, 3, 1000] {
                let keys = random(n, m, n as u64 + m);
                let mut got: Vec<(i64, usize)> = keys.iter().copied().zip(0..).collect();
                let mut want = got.clone();
                stable_sort(&mut got, |a, b| a.0 < b.0);
                want.sort_by_key(|a| a.0);
                assert_eq!(got, want, "n={n} m={m}");
            }
        }
    }

    #[test]
    fn guesses_sort_keys() {
        let sctx = superdb::Context::new();
        let guess = |sup: &str| {
            let v = superdb::sup::Reader::new(&sctx, sup.as_bytes())
                .next()
                .unwrap()
                .unwrap();
            guess_sort_key(&v.typ(&sctx)).join(".")
        };
        assert_eq!(guess("1"), "");
        assert_eq!(guess("{s:\"a\",x:1}"), "x");
        assert_eq!(guess("{s:\"a\",f:1.,u:1::uint8}"), "u");
        assert_eq!(guess("{s:\"a\",f:1.}"), "f");
        assert_eq!(guess("{t:2020-01-01T00:00:00Z,s:\"a\"}"), "s");
        assert_eq!(guess("{t:2020-01-01T00:00:00Z}"), "ts");
        assert_eq!(guess("{a:{b:\"x\",c:{d:1}}}"), "a.c.d");
        assert_eq!(guess("{a:{b:\"x\"}}"), "a");
        assert_eq!(guess("{d:1s}"), "d");
    }

    /// The sort key is guessed from the type of the first value of a
    /// vector that wraps a Dynamic (which has no type of its own), and
    /// the values of such a vector are copied, without a panic.
    #[test]
    fn guesses_from_wrapped_dynamic() {
        let sctx = superdb::Context::new();
        let mut b = DynamicValueBuilder::new();
        for v in ["{s:\"a\",x:2}", "\"b\"", "{x:1}"] {
            let v = superdb::sup::Reader::new(&sctx, v.as_bytes())
                .next()
                .unwrap()
                .unwrap();
            b.write_value(&sctx, &v);
        }
        let d = b.build(&sctx);
        assert!(matches!(d, Any::Dynamic(_)));
        let wrapped: [Any; 3] = [
            superdb_vector::View::new(d.clone(), vec![2, 1, 0]).into(),
            superdb_vector::Const::new(d.clone(), 2).into(),
            superdb_vector::NoRip { any: d.clone() }.into(),
        ];
        let rctx = rctx();
        for vec in wrapped {
            // The first value is {x:1}, {s:"a",x:2} and {s:"a",x:2}.
            let typ = type_at(&vec, 0);
            assert_eq!(guess_sort_key(&typ), ["x"], "{}", vec.go_type());
            let _ = new_comparator(&rctx, Vec::new(), &vec, false);
            let mut s = sort(Streams::boxed(vec![]), Which::Asc);
            s.append(vec.clone());
            assert_eq!(s.rows.len(), vec.len() as usize);
        }
    }

    fn sup(vec: &Any) -> Vec<String> {
        let mut f = superdb::sup::Formatter::new();
        superdb_vector::to_values(vec)
            .unwrap()
            .iter()
            .map(|v| f.format(v))
            .collect()
    }

    /// Keys of short strings take more memory than their values, and they
    /// count toward the limit, so the sort spills before its memory is
    /// several times the limit.
    #[test]
    fn counts_key_memory() {
        let sctx = superdb::Context::new();
        let vecs: Vec<Any> = (0..20)
            .map(|c| {
                let mut b = DynamicValueBuilder::new();
                for i in 0..1000 {
                    let v = superdb::Value::String(((c * 7 + i) % 10).to_string());
                    b.write_value(&sctx, &v);
                }
                b.build(&sctx)
            })
            .collect();
        // 20,000 values of 1 byte each, which alone never reach the limit.
        let mut s = spilling(Streams::boxed(vec![vecs.clone()]), Which::Asc, 100_000);
        s.append(vecs[0].clone());
        // A value's byte, its key's byte and end offset, and its row.
        assert!(s.nbytes >= 1000 * (1 + 1 + 8 + 8), "{}", s.nbytes);
        let mut s = spilling(Streams::boxed(vec![vecs]), Which::Asc, 100_000);
        let first = s.pull(false).unwrap().unwrap();
        assert!(s.spiller.is_some(), "didn't spill");
        assert_eq!(first.len(), 8192);
        let mut got = sup(&first);
        while let Some(vec) = s.pull(false).unwrap() {
            got.extend(sup(&vec));
        }
        assert_eq!(got.len(), 20_000);
        assert!(got.windows(2).all(|w| w[0] <= w[1]));
    }

    /// Sorting by the prefixes of the first sort key orders rows as
    /// comparing them does, stably: for each class of key, with nulls,
    /// ascending and descending, nulls first and last, and a second key.
    #[test]
    fn prefix_sort_orders_as_compare() {
        let sctx = superdb::Context::new();
        let classes: [&[&str]; 7] = [
            &[
                "\"\"",
                "\"a\"",
                "\"abcdefgh\"",
                "\"abcdefghi\"",
                "\"abcdefgh\\u0000\"",
                "\"abcdefgg\"",
                "\"b\"",
                "\"\\u00ff\"",
            ],
            &[
                "0x",
                "0x00",
                "0x0000000000000000",
                "0x000000000000000001",
                "0xff",
                "0xffffffffffffffffff",
            ],
            &[
                "0",
                "-1",
                "1",
                "-9223372036854775808",
                "9223372036854775807",
                "2::int8",
                "-3::int32",
            ],
            &[
                "0::uint64",
                "1::uint8",
                "18446744073709551615::uint64",
                "7::uint16",
            ],
            &[
                "0.",
                "-0.",
                "NaN",
                "+Inf",
                "-Inf",
                "1.5",
                "-1.5",
                "2.::float32",
                "5e-324",
            ],
            &["true", "false"],
            &["1970-01-01T00:00:00Z", "2024-01-01T00:00:00Z", "1s", "-1s"],
        ];
        let mut seed = 7u64;
        let mut next = move |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for (c, pool) in classes.iter().enumerate() {
            // Several vectors of records {a,b}, one of them viewed.
            let mut vecs = Vec::new();
            for v in 0..4 {
                let mut b = DynamicValueBuilder::new();
                for _ in 0..200 {
                    let a = if next(8) == 0 {
                        "null"
                    } else {
                        pool[next(pool.len())]
                    };
                    let sup = format!("{{a:{a},b:{}}}", next(3));
                    let val = superdb::sup::Reader::new(&sctx, sup.as_bytes())
                        .next()
                        .unwrap()
                        .unwrap();
                    b.write_value(&sctx, &val);
                }
                let vec = b.build(&sctx);
                vecs.push(if v == 1 {
                    pick(&vec, &(0..200).rev().collect::<Vec<u32>>())
                } else {
                    vec
                });
            }
            for order in [Which::Asc, Which::Desc] {
                for nulls in [Nulls::First, Nulls::Last] {
                    for second in [false, true] {
                        let field = |f: &str, order| {
                            SortExpr::new(
                                new_dotted_expr(
                                    &rctx(),
                                    &vec![ChainElem {
                                        id: f.to_string(),
                                        noneish: false,
                                        nullish: false,
                                    }],
                                ),
                                order,
                                nulls,
                            )
                        };
                        let mut exprs = vec![field("a", order)];
                        if second {
                            exprs.push(field("b", Which::Desc));
                        }
                        let mut s = Sort::new(&rctx(), Streams::boxed(vec![]), exprs, false);
                        for v in &vecs {
                            s.append(v.clone());
                        }
                        let cmp = s.cmp.as_ref().unwrap();
                        let keys = s.batches.iter().map(|b| &b.keys);
                        assert!(cmp.prefixer(keys).is_some(), "class {c}");
                        let mut want = s.rows.clone();
                        stable_sort(&mut want, |x, y| {
                            let (bx, by) = (&s.batches[x.0 as usize], &s.batches[y.0 as usize]);
                            cmp.compare(&bx.keys, x.1, &by.keys, y.1).is_lt()
                        });
                        s.sort_rows();
                        assert!(
                            s.rows == want,
                            "class {c} {order:?} {nulls:?} second key {second}"
                        );
                    }
                }
            }
        }
    }

    /// A stream of no values, first or after others, ends at once.
    #[test]
    fn empty_streams() {
        let parent = Streams::boxed(vec![vec![], vec![ints(&[2, 1])], vec![]]);
        let mut s = sort(parent, Which::Asc);
        assert!(s.pull(false).unwrap().is_none());
        assert_eq!(int_values(&s.pull(false).unwrap().unwrap()), [1, 2]);
        assert!(s.pull(false).unwrap().is_none());
        assert!(s.pull(false).unwrap().is_none());
    }
}
