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
use superdb_vector::scode::Builder;
use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{Any, Dynamic, DynamicValueBuilder, pick, stitch_vec, type_at, value_at};

use crate::context::Context;
use crate::error::Result;
use crate::expr::coerce::{is_float, is_integer};
use crate::expr::dot::new_dotted_expr;
use crate::expr::sortcmp::{Comparator, SortExpr, SortKeys};
use crate::op::spill::MergeSort;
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
    /// The values of the stream held in memory, a vector of copies of
    /// the values of each vector received.
    batches: Vec<Batch>,
    /// The (batch, slot) of each value of `batches`.
    rows: Vec<(u32, u32)>,
    /// The bytes of the values in `batches`, of the copies of their sort
    /// keys, and of `rows`.
    nbytes: usize,
    spiller: Option<MergeSort>,
    /// The values are sorted and the spiller is merging them.
    merging: bool,
    /// The next pull returns EOS.
    eos: bool,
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
            mem_max: MEM_MAX_BYTES.load(AtomicOrdering::Relaxed),
            cmp: None,
            batches: Vec::new(),
            rows: Vec::new(),
            nbytes: 0,
            spiller: None,
            merging: false,
            eos: false,
        }
    }

    fn reset(&mut self) {
        self.batches.clear();
        self.rows.clear();
        self.nbytes = 0;
        self.spiller = None;
        self.merging = false;
    }

    /// Copies the values of `vec`, which isn't empty, into memory (Go's
    /// `append`).
    fn append(&mut self, vec: &Any) {
        let mut b = DynamicValueBuilder::new();
        let mut scratch = Builder::new();
        for slot in 0..vec.len() {
            let (typ, body) = value_at(&mut scratch, vec, slot);
            self.nbytes += body.len();
            b.write(&typ, body);
        }
        let vec = b.build(&self.rctx.sctx);
        if self.cmp.is_none() {
            let exprs = self.exprs.take().unwrap_or_default();
            self.cmp = Some(new_comparator(&self.rctx, exprs, &vec, self.guess_reverse));
        }
        let keys = self.cmp.as_mut().unwrap().eval(&vec);
        // The copies of the keys and the rows count toward the limit as
        // well (Go counts only the values, and keys of short strings can
        // take more memory than their values).
        self.nbytes += keys.mem_size() + vec.len() as usize * size_of::<(u32, u32)>();
        let n = self.batches.len() as u32;
        self.rows.extend((0..vec.len()).map(|slot| (n, slot)));
        self.batches.push(Batch { vec, keys });
    }

    /// Sorts the rows held in memory, stably.
    fn sort_rows(&mut self) {
        let cmp = self.cmp.as_ref().unwrap();
        let batches = &self.batches;
        stable_sort(&mut self.rows, |a, b| {
            let (ka, kb) = (&batches[a.0 as usize].keys, &batches[b.0 as usize].keys);
            cmp.compare(ka, a.1, kb, b.1).is_lt()
        });
    }

    /// Sorts the values held in memory and writes them to a run of the
    /// spiller (Go's `MergeSort.Spill`).
    fn spill(&mut self) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        self.sort_rows();
        if self.spiller.is_none() {
            self.spiller = Some(MergeSort::new()?);
        }
        let spiller = self.spiller.as_mut().unwrap();
        let mut scratch = Builder::new();
        for &(batch, slot) in &self.rows {
            self.rctx.err()?;
            let (typ, body) = value_at(&mut scratch, &self.batches[batch as usize].vec, slot);
            spiller.write(&typ, body)?;
        }
        spiller.end_run()?;
        self.batches.clear();
        self.rows.clear();
        self.nbytes = 0;
        Ok(())
    }

    /// Returns the sorted values held in memory as one vector (Go's
    /// `send`).
    fn result(&mut self) -> Any {
        self.sort_rows();
        let mut tags = Vec::with_capacity(self.rows.len());
        let mut indexes: Vec<Vec<u32>> = vec![Vec::new(); self.batches.len()];
        for &(batch, slot) in &self.rows {
            tags.push(batch);
            indexes[batch as usize].push(slot);
        }
        let views: Vec<Any> = self
            .batches
            .iter()
            .zip(&indexes)
            .map(|(b, index)| pick(&b.vec, index))
            .collect();
        self.batches.clear();
        self.rows.clear();
        self.nbytes = 0;
        if views.len() == 1 {
            return views.into_iter().next().unwrap();
        }
        stitch_vec(&Dynamic::new(tags, views).into())
    }

    /// Returns the next vector merged from the spilled runs, or EOS once
    /// they're all merged.
    fn next_merged(&mut self) -> Result<Option<Any>> {
        let spiller = self.spiller.as_mut().unwrap();
        let cmp = self.cmp.as_mut().unwrap();
        match spiller.next(cmp, &self.rctx.sctx) {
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
        if self.eos {
            self.eos = false;
            return Ok(None);
        }
        if self.merging {
            if done {
                self.reset();
                return Ok(None);
            }
            self.rctx.err()?;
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
            self.append(&vec);
            if self.nbytes >= self.mem_max
                && let Err(err) = self.spill()
            {
                self.reset();
                return Err(err);
            }
        }
        if self.spiller.is_none() {
            if self.rows.is_empty() {
                return Ok(None);
            }
            self.eos = true;
            return Ok(Some(self.result()));
        }
        let res = self.spill().and_then(|()| {
            let spiller = self.spiller.as_mut().unwrap();
            spiller.start_merge(self.cmp.as_mut().unwrap(), &self.rctx.sctx)
        });
        if let Err(err) = res {
            self.reset();
            return Err(err);
        }
        self.merging = true;
        self.next_merged()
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

    use superdb_vector::{Any, pick};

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

    #[test]
    fn spill_files_are_removed() {
        let vals = random(2000, 100, 3);
        let parent = Streams::boxed(vec![pieces(&vals, 10), pieces(&vals, 10)]);
        let mut s = spilling(parent, Which::Asc, 100);
        // Done while merging the runs removes them.
        let first = s.pull(false).unwrap().unwrap();
        assert!(!first.is_empty());
        let dir = s.spiller.as_ref().unwrap().dir().to_path_buf();
        assert!(dir.exists());
        assert!(s.pull(true).unwrap().is_none());
        assert!(!dir.exists());
        // The next stream spills afresh.
        let mut want = vals.clone();
        want.sort();
        let first = s.pull(false).unwrap().unwrap();
        let dir = s.spiller.as_ref().unwrap().dir().to_path_buf();
        let mut got = int_values(&first);
        got.extend(drain(&mut s).unwrap());
        assert_eq!(got, want);
        assert!(!dir.exists());
        // Dropping a sort that's merging removes them too.
        let parent = Streams::boxed(vec![pieces(&vals, 10)]);
        let mut s = spilling(parent, Which::Asc, 100);
        s.pull(false).unwrap().unwrap();
        let dir = s.spiller.as_ref().unwrap().dir().to_path_buf();
        drop(s);
        assert!(!dir.exists());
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
            s.append(&vec);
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
        s.append(&vecs[0]);
        // A value's byte, its key's byte and end offset, and its row.
        assert!(s.nbytes >= 1000 * (1 + 1 + 8 + 8), "{}", s.nbytes);
        let mut s = spilling(Streams::boxed(vec![vecs]), Which::Asc, 100_000);
        let first = s.pull(false).unwrap().unwrap();
        assert!(s.spiller.is_some(), "didn't spill");
        assert_eq!(first.len(), 1024);
        let mut got = sup(&first);
        while let Some(vec) = s.pull(false).unwrap() {
            got.extend(sup(&vec));
        }
        assert_eq!(got.len(), 20_000);
        assert!(got.windows(2).all(|w| w[0] <= w[1]));
    }
}
