//! The uniq operator (Go's `runtime/op/uniq.go`).

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::Type;
use superdb_vector::{Any, DynamicValueBuilder, value_at};

use std::sync::Arc;

use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::{Evaluator, SuperDefuse};
use crate::vio::{BoxPuller, Puller};

/// Collapses each run of consecutive equal values into one value (Go's
/// `Uniq`).  With `with_count` (`uniq -c`), each output value is a record
/// `{value:<the value>,count:<length of its run>}`.
///
/// Two values are equal when they have the same type and the same
/// serialized body, as Go's `super.Value.Equal` compares them, so, e.g.,
/// `1` and `1::(int64|null)` are different values.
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
    /// The value of the current run and its length, if a run has begun.
    last: Option<(Type, Vec<u8>)>,
    count: i64,
    /// True after the final run of a stream has been returned, so the
    /// next pull returns EOS.
    eos: bool,
    /// Scratch for reading values out of vectors.
    pull_builder: Builder,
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
            pull_builder: Builder::new(),
            defuse: SuperDefuse::new(rctx),
        }
    }

    /// Discards the current run, so the next stream starts afresh.
    fn reset(&mut self) {
        self.last = None;
        self.count = 0;
    }

    /// Adds the value of type `typ` with body `body` to the current run,
    /// or, if it differs from the run's value, writes the run to `b` and
    /// starts a new run with it (Go's `writeUniq`).
    fn write_uniq(&mut self, b: &mut DynamicValueBuilder, typ: Type, body: &[u8]) -> Result<()> {
        match &self.last {
            Some((t, v)) if *t == typ && v.as_slice() == body => {
                self.count += 1;
            }
            _ => {
                if let Some((t, v)) = self.last.take() {
                    self.write_run(b, &t, &v)?;
                }
                self.last = Some((typ, body.to_vec()));
                self.count = 1;
            }
        }
        Ok(())
    }

    /// Writes the run of the value of type `typ` with body `body` to `b`,
    /// as a record with its count if `with_count` is set (Go's `wrap`).
    fn write_run(&self, b: &mut DynamicValueBuilder, typ: &Type, body: &[u8]) -> Result<()> {
        if !self.with_count {
            b.write(typ, body);
            return Ok(());
        }
        let rec = self
            .rctx
            .sctx
            .lookup_type_record(vec![
                superdb::Field::new("value", typ.clone()),
                superdb::Field::new("count", Type::INT64),
            ])
            .map_err(|e| Error::new(e.to_string()))?;
        let mut bytes = Vec::with_capacity(body.len() + 12);
        scode::append(&mut bytes, body);
        scode::append(&mut bytes, &scode::encode_int(self.count));
        b.write(&rec, &bytes);
        Ok(())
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
                let Some((typ, body)) = self.last.take() else {
                    return Ok(None);
                };
                let mut b = DynamicValueBuilder::new();
                self.write_run(&mut b, &typ, &body)?;
                self.reset();
                self.eos = true;
                return Ok(Some(b.build(&self.rctx.sctx)));
            };
            let vec = self.defuse.eval(&vec);
            let mut b = DynamicValueBuilder::new();
            let mut pb = std::mem::take(&mut self.pull_builder);
            let mut res = Ok(());
            for slot in 0..vec.len() {
                let (typ, body) = value_at(&mut pb, &vec, slot);
                res = self.write_uniq(&mut b, typ, body);
                if res.is_err() {
                    break;
                }
            }
            self.pull_builder = pb;
            res?;
            let out = b.build(&self.rctx.sctx);
            if !out.is_empty() {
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
}
