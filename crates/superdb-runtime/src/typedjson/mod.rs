//! Reading JSON into vectors of a given type.
//!
//! The JSON reader ([`superdb_sio::jsonio::VectorBuilder`]) gives each
//! value the type of what it holds and fuses a batch's values into super
//! vectors.  Loading JSON as values of a known type `T` (e.g., the sum of
//! the record types of GitHub's events, as a type subquery computes it,
//! for ingest into a SuperTable) then takes three steps: read fused,
//! defuse, and cast to `T`.  A [`TypedBuilder`] does it in one, building
//! each batch of values straight into vectors of `T`.
//!
//! What it gives is defined as that cast: for each JSON value `v`, its
//! value is `cast(defuse(read(v)), T)`, with the cast of
//! [`crate::expr::cast::cast`] (so the `cast` function's, and the book's
//! cast.md rules).  That decides absent and extra fields, options and
//! nulls, numbers cast to narrower types, strings cast to timestamps, IPs
//! and the like, and the member of a union a value goes in.
//!
//! Most values cast to a value of `T` itself, and the builder builds those
//! directly (see [`build`]): a record's fields go in the columns of `T`'s
//! fields (extra fields are checked and dropped, absent optional fields are
//! nones), a union's values go in one builder per member, and a scalar is
//! kept as read and cast with the runtime's cast when the batch is done, a
//! column at a time.  A value whose cast isn't a value of `T` (it has an
//! error in it, or a type that isn't `T`'s, as when a field the type
//! requires is absent) is read the slow way, by the fused reader, defuse
//! and cast, and put in the batch's vector in its place.  So the result is
//! always the cast's, and only the values that don't fit `T` cost what the
//! cast costs.
//!
//! A union's member is the one the cast picks, which depends on the whole
//! type of the value.  For a scalar, that's known from its kind.  For a
//! record or array (unless the union is `T|null`, where it's always `T`),
//! the builder hashes the value's type with a parse that builds nothing
//! (see [`shape`]) and looks up the member chosen for that type before,
//! asking the cast only for a type it hasn't seen.  In the common case of
//! one record type per event kind, each value goes straight to its
//! member's builders.
//!
//! The modules:
//!
//! | Module    | What it does |
//! |-----------|--------------|
//! | this one  | [`TypedBuilder`], which builds a batch and handles the values that don't fit, and [`Reader`], which reads a stream |
//! | [`plan`]  | compiles `T` into what each position does with a value |
//! | [`build`] | the builders, the parser's callbacks that fill them, and the vectors they make |
//! | [`shape`] | the hash of a value's type, for picking union members |

mod build;
mod plan;
mod shape;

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
    /// The types of records and arrays looked up for a union's member, and
    /// how many of them weren't seen before.
    pub shape_lookups: u64,
    pub shape_misses: u64,
}

/// Builds batches of JSON values into vectors of a type.  A builder keeps
/// the union members it has chosen from batch to batch, so each parallel
/// reader has its own.
pub struct TypedBuilder {
    rctx: Arc<Context>,
    typ: Type,
    plans: plan::Plans,
    choices: build::Choices,
    tree: build::Tree,
    /// The builder of the values read the slow way.
    slow: VectorBuilder,
    stats: Stats,
}

impl TypedBuilder {
    /// A builder of vectors of `typ`, a type in `rctx`'s type context.  As
    /// with the `cast` function, `all` in the type is `super(all)`.
    pub fn new(rctx: &Arc<Context>, typ: &Type) -> TypedBuilder {
        let typ = rctx.sctx.any_to_super(typ);
        TypedBuilder {
            plans: plan::Plans::new(&typ),
            rctx: rctx.clone(),
            typ,
            choices: build::Choices::new(),
            tree: build::Tree::default(),
            slow: VectorBuilder::new(&rctx.sctx),
            stats: Stats::default(),
        }
    }

    /// The type the builder builds.
    pub fn typ(&self) -> &Type {
        &self.typ
    }

    pub fn stats(&self) -> Stats {
        Stats {
            shape_lookups: self.choices.lookups,
            shape_misses: self.choices.misses,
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
                &mut self.tree,
                &mut self.choices,
                &self.rctx.sctx,
            );
            let mut more = false;
            let mut failed = None;
            for (i, b) in bad.iter_mut().enumerate().take(n) {
                if *b {
                    continue;
                }
                match p.row(i as u32, table.get(i)) {
                    Ok(true) => {}
                    Ok(false) => {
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
        let vec = self.slow_path(table, &slow);
        if slow.len() == n {
            return (Some(vec), err);
        }
        (Some(combine(&typed, &slow, vec)), err)
    }

    /// The values of the rows `rows` of `table` read the slow way: read
    /// by the fused reader, defused and cast.
    fn slow_path(&mut self, table: &BytesTable, rows: &[u32]) -> Any {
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
        let (vec, err) = self.slow.build(&batch, None);
        // The rows were parsed and checked already.
        debug_assert!(err.is_none(), "slow path: {err:?}");
        let vec = vec.expect("values");
        slow_cast(&self.rctx, &vec, &self.typ)
    }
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
pub struct Reader<R> {
    stream: Stream<R>,
    builder: TypedBuilder,
    /// The error after the values last returned.
    err: Option<Error>,
    done: bool,
}

impl<R: Read> Reader<R> {
    /// A reader of `r` into vectors of `typ`, a type in `rctx`'s type
    /// context, in batches of the JSON reader's default size.
    pub fn new(rctx: &Arc<Context>, r: R, typ: &Type) -> Reader<R> {
        Reader {
            stream: Stream::new(r, DEFAULT_INPUT_CAP, DEFAULT_BYTE_CAP),
            builder: TypedBuilder::new(rctx, typ),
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
