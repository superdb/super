//! Reading JSON into vectors of a given type.
//!
//! The JSON reader ([`superdb_sio::jsonio::VectorBuilder`]) gives each
//! value the type of what it holds and fuses a batch's values into super
//! vectors.  Loading JSON as values of a known type `T` (e.g., the sum of
//! the record types of GitHub's events, as a type subquery computes it,
//! for ingest into a SuperTable) then takes three steps: read fused,
//! defuse, and cast to `T`.  This module reads it as values of `T` in two
//! other ways, which give the same values:
//!
//! - a [`TypedBuilder`] compiles `T` into a matcher over its positions
//!   (see [`matcher`]), which follows the parser's events (keys, scalars,
//!   and the starts and ends of objects and arrays) from state to state, a
//!   union being an alternation of its members, with each transition
//!   computed once and then looked up, and builds each value straight into
//!   vectors of `T` (see [`build`]).  Where the matcher can't tell yet which
//!   member of a union an object or array is (e.g., a GitHub event, until a
//!   key of its payload says which kind it is), the builder records its
//!   events and replays them into the member's builders once it can;
//! - a [`FuseCastBuilder`] reads each batch with the fused reader into a
//!   plain fused vector, without the values' own types (see [`fused`]),
//!   and casts it to `T` a column at a time (see [`fusecast`]), deciding
//!   which member of a union each row is from the presence of fields and
//!   the kinds of values, and handing the columns over as they are where
//!   it can.
//!
//! Which JSON values fit which positions of `T` is in [`plan`].  `T` is
//! checked first (see [`check`]): it may not have a union with `missing`
//! (an absent field is an optional field), nor be ambiguous (a JSON value
//! may fit `T` in only one way).  A value that fits `T` gets the value it
//! fits as, which is the cast's (`cast(defuse(read(v)), T)`, with the cast
//! of [`crate::expr::cast::cast`]) except where the cast's best fit picks
//! another member of a union (the string `"1"` is a string in
//! `int32|string`, where the cast makes it an `int32`).  A value that
//! doesn't fit `T`, or whose scalars' casts fail, is read the slow way, by
//! the fused reader, defuse and cast, and put in the batch's vector in its
//! place, so it's the cast's.
//!
//! The modules:
//!
//! | Module       | What it does |
//! |--------------|--------------|
//! | this one     | [`TypedBuilder`], which builds a batch and handles the values that don't fit, and [`Reader`], which reads a stream with either builder |
//! | [`plan`]     | compiles `T` into its positions, and says which JSON values fit them |
//! | [`check`]    | rejects a `T` with `missing` in a union, or an ambiguous `T` |
//! | [`matcher`]  | the states and cached transitions that match values against `T` |
//! | [`build`]    | the matcher's builders, the parser's callbacks that match and fill them, and the vectors they make |
//! | [`fused`]    | [`FuseCastBuilder`]: the plain fused read of a batch, with `T`'s maps, its cast, and the values that don't fit |
//! | [`fusecast`] | the cast of a plain fused vector to `T`, which doesn't depend on JSON |

mod build;
mod check;
mod fusecast;
mod fused;
mod matcher;
mod plan;

pub use fused::FuseCastBuilder;

#[cfg(test)]
mod difftest;
#[cfg(test)]
mod tests;

use std::io::Read;
use std::sync::Arc;

use superdb::Type;
use superdb_sio::Error;
use superdb_sio::jsonio::{
    Batch, BytesTable, DEFAULT_BYTE_CAP, DEFAULT_INPUT_CAP, Stream, VectorBuilder, preorder_err,
};
use superdb_vector::{Any, combine};

use crate::context::Context;
use crate::expr::cast::cast;
use crate::expr::{Evaluator, SuperDefuse};

/// What a [`TypedBuilder`] has done, for tests and benchmarks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// The values built directly as values of the type.
    pub typed: u64,
    /// The values read the slow way, since their casts aren't values of
    /// the type.
    pub slow: u64,
    /// The passes over batches: a batch with values read the slow way is
    /// built again without them.
    pub passes: u64,
    /// The recordings of objects and arrays whose union member wasn't
    /// known at their start, replayed once it was.
    pub replays: u64,
    /// The values the matcher found to fit in two ways (which the check of
    /// the type rules out), read the slow way.
    pub ambiguous: u64,
    /// The matcher's states.
    pub states: u64,
}

/// Builds batches of JSON values into vectors of a type.  A builder keeps
/// its matcher's states from batch to batch, so each parallel reader has
/// its own.
pub struct TypedBuilder {
    rctx: Arc<Context>,
    typ: Type,
    plans: plan::Plans,
    matcher: matcher::Matcher,
    counts: build::Counts,
    tree: build::Tree,
    /// The builder of the values read the slow way.
    slow: VectorBuilder,
    stats: Stats,
}

impl TypedBuilder {
    /// A builder of vectors of `typ`, a type in `rctx`'s type context, or
    /// the error that says why the type isn't one the reader reads (see
    /// [`check`]).  As with the `cast` function, `all` in the type is
    /// `super(all)`.
    pub fn new(rctx: &Arc<Context>, typ: &Type) -> Result<TypedBuilder, Error> {
        let typ = rctx.sctx.any_to_super(typ);
        let plans = plan::Plans::new(&typ);
        check::check(rctx, &plans).map_err(|r| Error::new(r.msg))?;
        Ok(TypedBuilder {
            plans,
            rctx: rctx.clone(),
            typ,
            matcher: matcher::Matcher::new(),
            counts: build::Counts::default(),
            tree: build::Tree::default(),
            slow: VectorBuilder::new(&rctx.sctx),
            stats: Stats::default(),
        })
    }

    /// The type the builder builds.
    pub fn typ(&self) -> &Type {
        &self.typ
    }

    pub fn stats(&self) -> Stats {
        Stats {
            replays: self.counts.replays,
            ambiguous: self.counts.ambiguous,
            states: self.matcher.states.len() as u64,
            ..self.stats
        }
    }

    /// Builds the values of `batch` and returns their vector (`None` if
    /// there are none) and the error, if any, after them, as
    /// [`VectorBuilder::build`] does (without map paths): an error in a
    /// value, which ends the values, or else the batch's own.
    pub fn build(&mut self, batch: &Batch) -> (Option<Any>, Option<Error>) {
        let table = &batch.table;
        let mut n = table.len();
        let mut err = None;
        let mut bad = vec![false; n];
        let typed = loop {
            self.stats.passes += 1;
            self.tree.reset(&self.plans);
            let mut p = build::Parse::new(
                &self.plans,
                &mut self.matcher,
                &mut self.tree,
                &mut self.counts,
            );
            let mut more = false;
            let mut failed = None;
            for (i, b) in bad.iter_mut().enumerate().take(n) {
                if *b {
                    continue;
                }
                match p.row(i as u32, table.get(i)) {
                    Ok(build::Row::Typed) => {}
                    // A row that built nothing needn't be built again.
                    Ok(build::Row::Bad) => *b = true,
                    Ok(build::Row::BadBuilt) => {
                        *b = true;
                        more = true;
                    }
                    Err(e) => {
                        failed = Some((i, e));
                        break;
                    }
                }
            }
            if let Some((i, e)) = failed {
                // The values before the bad one are built again, without
                // what the bad one built.
                err = Some(preorder_err(i, batch.start, table, e));
                n = i;
                bad.truncate(n);
                continue;
            }
            if more {
                // The rows found bad are left out of the next pass.
                continue;
            }
            match build::materialize(&self.rctx, &self.plans, &mut self.tree) {
                Ok(vec) => break vec,
                Err(rows) => rows.into_iter().for_each(|r| bad[r as usize] = true),
            }
        };
        let err = err.or_else(|| batch.err.as_ref().map(|e| Error::new(e.to_string())));
        if n == 0 {
            return (None, err);
        }
        let slow: Vec<u32> = (0..n as u32).filter(|&i| bad[i as usize]).collect();
        self.stats.slow += slow.len() as u64;
        self.stats.typed += (n - slow.len()) as u64;
        if slow.is_empty() {
            return (Some(typed), err);
        }
        let vec = slow_path(&self.rctx, &mut self.slow, table, &slow, &self.typ);
        if slow.len() == n {
            return (Some(vec), err);
        }
        (Some(combine(&typed, &slow, vec)), err)
    }
}

impl BuildBatch for TypedBuilder {
    fn build(&mut self, batch: &Batch) -> (Option<Any>, Option<Error>) {
        TypedBuilder::build(self, batch)
    }

    fn stats(&self) -> Stats {
        TypedBuilder::stats(self)
    }
}

/// A builder of batches of JSON values into vectors of a type, which a
/// [`Reader`] reads with.
pub trait BuildBatch {
    /// Builds the values of `batch` and returns their vector (`None` if
    /// there are none) and the error, if any, after them: an error in a
    /// value, which ends the values, or else the batch's own.
    fn build(&mut self, batch: &Batch) -> (Option<Any>, Option<Error>);

    fn stats(&self) -> Stats;
}

/// The values of the rows `rows` of `table` read the slow way (with
/// `slow`): read by the fused reader, defused and cast to `typ`.
fn slow_path(
    rctx: &Arc<Context>,
    slow: &mut VectorBuilder,
    table: &BytesTable,
    rows: &[u32],
    typ: &Type,
) -> Any {
    {
        let mut sub = BytesTable {
            bytes: Vec::new(),
            offsets: vec![0],
        };
        for &r in rows {
            sub.bytes.extend_from_slice(table.get(r as usize));
            sub.offsets.push(sub.bytes.len());
        }
        let batch = Batch {
            table: sub,
            start: 1,
            err: None,
        };
        let (vec, err) = slow.build(&batch, None);
        // The rows were parsed and checked already.
        debug_assert!(err.is_none(), "slow path: {err:?}");
        let vec = vec.expect("values");
        slow_cast(rctx, &vec, typ)
    }
}

/// True if the cast's best fit agrees with the readers for `typ` (see
/// `check::agree`).
#[cfg(test)]
fn cast_agrees(rctx: &Arc<Context>, typ: &Type) -> bool {
    let typ = rctx.sctx.any_to_super(typ);
    check::agree::cast_agrees(rctx, &plan::Plans::new(&typ)).is_ok()
}

/// Checks `typ` as [`TypedBuilder::new`] does.
#[cfg(test)]
fn check_type(rctx: &Arc<Context>, typ: &Type) -> Result<(), check::Rejection> {
    let typ = rctx.sctx.any_to_super(typ);
    check::check(rctx, &plan::Plans::new(&typ))
}

/// The slow path's defuse and cast of `vec`, a vector from the fused
/// reader, to `typ` (as `cast(this, T)` after the JSON reader).
fn slow_cast(rctx: &Arc<Context>, vec: &Any, typ: &Type) -> Any {
    let vec = SuperDefuse::new(rctx).eval(vec);
    cast(rctx, &vec, typ)
}

/// The slow path for a whole batch, as the oracle of the tests and the
/// baseline of the benchmark: the fused reader, defuse and cast.
pub fn read_slow(
    rctx: &Arc<Context>,
    builder: &mut VectorBuilder,
    batch: &Batch,
    typ: &Type,
) -> (Option<Any>, Option<Error>) {
    let typ = rctx.sctx.any_to_super(typ);
    let (vec, err) = builder.build(batch, None);
    (vec.map(|v| slow_cast(rctx, &v, &typ)), err)
}

/// Reads a JSON stream (NDJSON, concatenated values, or arrays of values,
/// as the JSON reader takes them) into vectors of a type, one batch at a
/// time on the caller's thread.
pub struct Reader<R, B = TypedBuilder> {
    stream: Stream<R>,
    builder: B,
    /// The error after the values last returned.
    err: Option<Error>,
    done: bool,
}

impl<R: Read> Reader<R> {
    /// A reader of `r` into vectors of `typ`, a type in `rctx`'s type
    /// context, in batches of the JSON reader's default size, or the error
    /// that says why the type isn't one the reader reads.
    pub fn new(rctx: &Arc<Context>, r: R, typ: &Type) -> Result<Reader<R>, Error> {
        Ok(Reader::with_builder(r, TypedBuilder::new(rctx, typ)?))
    }
}

impl<R: Read, B: BuildBatch> Reader<R, B> {
    /// A reader of `r` that builds its batches, of the JSON reader's
    /// default size, with `builder`.
    pub fn with_builder(r: R, builder: B) -> Reader<R, B> {
        Reader {
            stream: Stream::new(r, DEFAULT_INPUT_CAP, DEFAULT_BYTE_CAP),
            builder,
            err: None,
            done: false,
        }
    }

    /// The next batch's vector, or `None` at the end of the input.
    pub fn read(&mut self) -> Result<Option<Any>, Error> {
        loop {
            if let Some(err) = self.err.take() {
                return Err(err);
            }
            if self.done {
                return Ok(None);
            }
            let Some(batch) = self.stream.next() else {
                self.done = true;
                return Ok(None);
            };
            let (vec, err) = self.builder.build(&batch);
            self.stream.recycle(batch.table);
            if err.is_some() {
                self.done = true;
                self.err = err;
            }
            if vec.is_some() {
                return Ok(vec);
            }
        }
    }

    pub fn stats(&self) -> Stats {
        self.builder.stats()
    }
}
