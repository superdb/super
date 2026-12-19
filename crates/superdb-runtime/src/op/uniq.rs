//! The uniq operator (Go's `runtime/op/uniq.go`).

use std::sync::Arc;

use superdb_vector::types::Type;
use superdb_vector::vbuild::DynamicBuilder;
use superdb_vector::{Any, Dynamic, Int, Record, equal_values, pick};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::{Evaluator, SuperDefuse};
use crate::op::sort::unwrap_dynamic;
use crate::vio::{BoxPuller, Puller};

/// Collapses each run of consecutive equal values into one value (Go's
/// `Uniq`).  With `with_count` (`uniq -c`), each output value is a record
/// `{value:<the value>,count:<length of its run>}`.
///
/// Two values are equal when they have the same type and the same
/// serialized body, as Go's `super.Value.Equal` compares them, so, e.g.,
/// `1` and `1::(int64|null)` are different values.  Each vector's values
/// are compared with the values before them a vector at a time
/// ([`equal_values`]), and the first value of each run is picked.
///
/// Super values are compared as their defused values (each with its own
/// type), not as values of the super type, whose layout depends on the
/// other values of their vector (Go bug, see port/DIVERGENCES.md).
///
/// A run may span vectors, so the last run of a vector is held until a
/// value that differs from it arrives or the stream ends.  The output
/// thus doesn't depend on where the input's vectors begin and end.
pub struct Uniq {
    rctx: Arc<Context>,
    parent: BoxPuller,
    with_count: bool,
    /// The value of the current run, a vector of one value, if a run has
    /// begun, and the run's length.
    last: Option<Any>,
    count: i64,
    /// True after the final run of a stream has been returned, so the
    /// next pull returns EOS.
    eos: bool,
    defuse: SuperDefuse,
}

impl Uniq {
    /// Go's `NewUniq`.
    pub fn new(rctx: &Arc<Context>, parent: BoxPuller, with_count: bool) -> Uniq {
        Uniq {
            rctx: rctx.clone(),
            parent,
            with_count,
            last: None,
            count: 0,
            eos: false,
            defuse: SuperDefuse::new(rctx),
        }
    }

    /// Discards the current run, so the next stream starts afresh.
    fn reset(&mut self) {
        self.last = None;
        self.count = 0;
    }

    /// Adds the values of `vec`, which isn't empty, to the runs (Go's
    /// `writeUniq` for each value).  Returns the runs that end in it, if
    /// any, and holds the last.
    fn runs(&mut self, vec: &Any) -> Result<Option<Any>> {
        let n = vec.len();
        // The slots of vec at which runs begin.
        let next: Vec<u32> = (1..n).collect();
        let same = equal_values(
            vec,
            &next,
            vec,
            &next.iter().map(|i| i - 1).collect::<Vec<_>>(),
        );
        let mut starts: Vec<u32> = Vec::new();
        let continues = match &self.last {
            Some(last) => equal_values(last, &[0], vec, &[0])[0],
            None => false,
        };
        if !continues {
            starts.push(0);
        }
        starts.extend(
            next.iter()
                .zip(&same)
                .filter(|(_, s)| !**s)
                .map(|(i, _)| *i),
        );
        let Some(&last_start) = starts.last() else {
            self.count += i64::from(n);
            return Ok(None);
        };
        let mut b = DynamicBuilder::new();
        let mut counts = Vec::with_capacity(starts.len());
        if let Some(last) = self.last.take() {
            b.write(&last);
            counts.push(self.count + i64::from(starts[0]));
        }
        let ended = &starts[..starts.len() - 1];
        if !ended.is_empty() {
            b.write(&pick(vec, ended));
            counts.extend(starts.windows(2).map(|w| i64::from(w[1] - w[0])));
        }
        self.last = Some(pick(vec, &[last_start]));
        self.count = i64::from(n - last_start);
        if b.is_empty() {
            return Ok(None);
        }
        self.wrap(b.build(), counts).map(Some)
    }

    /// The values of `vec`, as records with their `counts` if
    /// `with_count` is set (Go's `wrap`).
    fn wrap(&self, vec: Any, counts: Vec<i64>) -> Result<Any> {
        if !self.with_count {
            return Ok(vec);
        }
        let Any::Dynamic(d) = &vec else {
            return self.wrap1(vec, counts);
        };
        let mut by_tag: Vec<Vec<i64>> = vec![Vec::new(); d.values.len()];
        for (&tag, count) in d.tags.iter().zip(counts) {
            by_tag[tag as usize].push(count);
        }
        let values = d
            .values
            .iter()
            .zip(by_tag)
            .map(|(v, counts)| self.wrap1(v.clone(), counts))
            .collect::<Result<_>>()?;
        Ok(Dynamic::new(d.tags.clone(), values).into())
    }

    /// The values of `vec`, which are of one type, as records with their
    /// `counts`.
    fn wrap1(&self, vec: Any, counts: Vec<i64>) -> Result<Any> {
        let typ = self
            .rctx
            .sctx
            .lookup_type_record(vec![
                superdb::Field::new("value", vec.typ()),
                superdb::Field::new("count", Type::INT64),
            ])
            .map_err(|e| Error::new(e.to_string()))?;
        let n = vec.len();
        let counts = Int::new(Type::INT64, counts).into();
        Ok(Record::new(typ, vec![vec, counts], n).into())
    }
}

impl Puller for Uniq {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if self.eos {
            // The final run was returned by the last pull.  Done isn't
            // passed upstream after EOS.
            self.eos = false;
            return Ok(None);
        }
        if done {
            // Go returns the pending run here instead of EOS, which hangs
            // a subquery whose body is `uniq | head` (see
            // port/DIVERGENCES.md).  The pending run isn't wanted, so
            // discard it and end the stream.
            self.reset();
            self.parent.pull(true)?;
            return Ok(None);
        }
        loop {
            self.rctx.err()?;
            let Some(vec) = self.parent.pull(false)? else {
                let Some(last) = self.last.take() else {
                    return Ok(None);
                };
                let mut b = DynamicBuilder::new();
                b.write(&last);
                let out = self.wrap(b.build(), vec![self.count]);
                self.reset();
                self.eos = true;
                return out.map(Some);
            };
            if vec.is_empty() {
                continue;
            }
            let vec = self.defuse.eval(&unwrap_dynamic(vec));
            if let Some(out) = self.runs(&vec)? {
                return Ok(Some(out));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op::testing::{Streams, drain, ints, rctx};

    fn uniq(streams: Vec<Vec<Any>>) -> Uniq {
        Uniq::new(&rctx(), Streams::boxed(streams), false)
    }

    #[test]
    fn runs_span_vectors() {
        let mut u = uniq(vec![vec![
            ints(&[1, 1, 2]),
            ints(&[2, 2]),
            ints(&[2, 3, 3]),
            ints(&[3]),
        ]]);
        assert_eq!(drain(&mut u).unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn batch_boundaries_dont_matter() {
        let vals: Vec<i64> = (0..200).map(|i| (i * 7 / 5) % 4).collect();
        let want = drain(&mut uniq(vec![vec![ints(&vals)]])).unwrap();
        for size in [1, 2, 3, 7, 64, 199] {
            let vecs = vals.chunks(size).map(ints).collect();
            assert_eq!(drain(&mut uniq(vec![vecs])).unwrap(), want, "size {size}");
        }
    }

    #[test]
    fn each_stream_starts_afresh() {
        let mut u = uniq(vec![vec![ints(&[1, 1])], vec![ints(&[1, 2])]]);
        assert_eq!(drain(&mut u).unwrap(), vec![1]);
        assert_eq!(drain(&mut u).unwrap(), vec![1, 2]);
    }

    #[test]
    fn done_discards_the_pending_run() {
        let mut u = uniq(vec![
            vec![ints(&[1, 1, 2]), ints(&[3])],
            vec![ints(&[4, 4])],
        ]);
        let first = u.pull(false).unwrap().unwrap();
        assert_eq!(crate::op::testing::int_values(&first), vec![1]);
        // Done ends the stream at once, without the pending 2.
        assert!(u.pull(true).unwrap().is_none());
        assert_eq!(drain(&mut u).unwrap(), vec![4]);
    }

    /// The values of `vec`, in SUP.
    fn sups(vec: &Any) -> Vec<String> {
        let mut f = superdb::sup::Formatter::new();
        superdb_vector::to_values(vec)
            .unwrap()
            .iter()
            .map(|v| f.format(v))
            .collect()
    }

    /// Uniq takes vectors that wrap a Dynamic, and runs of values of
    /// several types that span them.
    #[test]
    fn wrapped_dynamics() {
        let rctx = rctx();
        let sctx = &rctx.sctx;
        let dynamic = |vals: &[superdb::Value]| {
            let mut b = superdb_vector::DynamicValueBuilder::new();
            for v in vals {
                b.write_value(sctx, v);
            }
            let d = b.build(sctx);
            let rev: Vec<u32> = (0..d.len()).rev().collect();
            Any::from(superdb_vector::View::new(d, rev))
        };
        let (i, s) = (superdb::Value::Int64, |v: &str| {
            superdb::Value::String(v.into())
        });
        // Reversed by their views: 1 1 "a" "a" | "a" 2 2 | 2 "b".
        let vecs = vec![
            dynamic(&[s("a"), s("a"), i(1), i(1)]),
            dynamic(&[i(2), i(2), s("a")]),
            dynamic(&[s("b"), i(2)]),
        ];
        let mut u = Uniq::new(&rctx, Streams::boxed(vec![vecs]), true);
        let mut got = Vec::new();
        while let Some(vec) = u.pull(false).unwrap() {
            got.extend(sups(&vec));
        }
        assert_eq!(
            got,
            [
                "{value:1,count:2}",
                "{value:\"a\",count:3}",
                "{value:2,count:3}",
                "{value:\"b\",count:1}"
            ]
        );
    }
}
