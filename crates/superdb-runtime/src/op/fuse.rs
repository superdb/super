//! The fuse and superfuse operators (Go's `runtime/op/fuse.go`).
//!
//! Both read their whole input, fuse the types of its values, and then
//! upcast every value to the fused type.  `fuse` upcasts to the fuser's
//! supertype, which has plain unions where the input's types differ, and
//! `superfuse` ("complete" in the DAG) upcasts to the fused type, which
//! has super types there, so each value keeps its own type as the subtype
//! of a super value.
//!
//! Super values in the input are defused first, so fusing fused data
//! fuses the types of the values it holds.

// Types are hash keys here as in Go: a type's hash and equality depend
// only on its immutable identity, not on the caches inside it.
#![allow(clippy::mutable_key_type)]

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use superdb::Fuser;
use superdb_vector::types::{Type, format_type};
use superdb_vector::{APPLY_NONE, Any, Error as ErrorVec};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::function::fuse::Upcast;
use crate::expr::{Evaluator, SuperDefuse, apply_all};
use crate::vio::{BoxPuller, Puller};

/// Fuses its input's values to one type (Go's `Fuse`).
pub struct Fuse {
    rctx: Arc<Context>,
    parent: BoxPuller,
    /// Whether to upcast to the fused type (superfuse) rather than the
    /// supertype (fuse).
    complete: bool,
    /// The defused input not yet returned, or `None` before the input is
    /// read.
    vecs: Option<VecDeque<Any>>,
    /// The type every value is upcast to, once the input is read.  `None`
    /// for empty input.
    target: Option<Type>,
    upcaster: Upcast,
    defuser: SuperDefuse,
}

impl Fuse {
    /// Go's `NewFuse`.
    pub fn new(rctx: &Arc<Context>, parent: BoxPuller, complete: bool) -> Fuse {
        Fuse {
            rctx: rctx.clone(),
            parent,
            complete,
            vecs: None,
            target: None,
            upcaster: Upcast::new(rctx),
            defuser: SuperDefuse::new(rctx),
        }
    }

    /// Reads the whole input, defusing each vector and fusing the types of
    /// its values, and computes the type to upcast to.
    ///
    /// The types are fused in the order of the values that first have
    /// them, so the fuser (whose result doesn't depend on that order
    /// anyway) sees the same sequence however the input is split into
    /// vectors.
    fn read_input(&mut self) -> Result<VecDeque<Any>> {
        let mut fuser = Fuser::new(&self.rctx.sctx);
        let mut vecs = VecDeque::new();
        while let Some(vec) = self.parent.pull(false)? {
            self.rctx.err()?;
            let defused = self.defuser.eval(&vec);
            for t in value_types(&defused) {
                fuser
                    .fuse(&t)
                    .map_err(|e| Error::new(format!("fuse: {e}")))?;
            }
            vecs.push_back(defused);
        }
        self.target = if self.complete {
            fuser.fused_type()
        } else {
            fuser.super_type()
        };
        Ok(vecs)
    }

    /// Go's `upcast`: `vec` upcast to the target type, or an error for each
    /// value that isn't a subtype of it.
    fn upcast(&mut self, vec: Any) -> Any {
        let Some(target) = self.target.clone() else {
            return vec;
        };
        let sctx = self.rctx.sctx.clone();
        let upcaster = &mut self.upcaster;
        apply_all(
            APPLY_NONE,
            |vecs| match upcaster.cast(&vecs[0], &target) {
                Some(out) => out,
                None => {
                    let msg = format!("cannot upcast to {}", format_type(&target));
                    ErrorVec::new_wrapped(&sctx, &msg, &vecs[0]).into()
                }
            },
            vec![vec],
        )
    }

    /// Forgets the current stream so the next pull starts a new one.
    fn reset(&mut self) {
        self.vecs = None;
        self.target = None;
    }
}

impl Puller for Fuse {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.reset();
            return self.parent.pull(true);
        }
        if self.vecs.is_none() {
            let vecs = self.read_input()?;
            self.vecs = Some(vecs);
        }
        let next = self.vecs.as_mut().and_then(VecDeque::pop_front);
        match next {
            Some(vec) => Ok(Some(self.upcast(vec))),
            None => {
                // EOS: the next pull starts a new stream.
                self.reset();
                Ok(None)
            }
        }
    }
}

/// The distinct types of the values of `vec`, in the order of the values
/// that first have them.
fn value_types(vec: &Any) -> Vec<Type> {
    let mut seen = HashSet::new();
    let mut types = Vec::new();
    match vec {
        Any::Dynamic(d) => {
            // A Dynamic's tags say which of its vectors holds each value.
            let mut done = vec![false; d.values.len()];
            for &tag in d.tags.iter() {
                let tag = tag as usize;
                if !done[tag] {
                    done[tag] = true;
                    let t = d.values[tag].typ();
                    if seen.insert(t.clone()) {
                        types.push(t);
                    }
                }
            }
        }
        vec if !vec.is_empty() => types.push(vec.typ()),
        _ => {}
    }
    types
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op::testing::rctx;
    use crate::vio::VecPuller;
    use superdb_vector::{from_values, to_values};

    /// The values of `texts` (in SUP), split into vectors of `chunk`
    /// values.
    fn vecs(rctx: &Context, texts: &[&str], chunk: usize) -> Vec<Any> {
        let vals: Vec<superdb::Value> = texts
            .iter()
            .map(|t| superdb::sup::parse_value(&rctx.sctx, t).unwrap())
            .collect();
        vals.chunks(chunk)
            .map(|c| from_values(&rctx.sctx, c).unwrap())
            .collect()
    }

    /// The output of fuse (or superfuse, if `complete`) on `texts` split
    /// into vectors of `chunk` values, as SUP with super values shown.
    fn run(texts: &[&str], chunk: usize, complete: bool) -> Vec<String> {
        let rctx = rctx();
        let parent = Box::new(VecPuller::new(vecs(&rctx, texts, chunk)));
        let mut op = Fuse::new(&rctx, parent, complete);
        let mut f = superdb::sup::Formatter::new().superfused();
        let mut out = Vec::new();
        while let Some(vec) = op.pull(false).unwrap() {
            for v in to_values(&vec).unwrap() {
                out.push(f.format(&v));
            }
        }
        out
    }

    const INPUT: &[&str] = &[
        "{a:1}",
        r#"{b:"x",a:2}"#,
        r#"[1,"s"]"#,
        "{a:{c:[1.5]}}",
        r#"super("u"::(int64|string),<string>)"#,
        "null",
        r#"error("e")"#,
        "[]::[int64]",
        "set[1::uint8]",
        r#"{b:"y"}"#,
    ];

    #[test]
    fn batch_boundaries() {
        for complete in [false, true] {
            let want = run(INPUT, INPUT.len(), complete);
            assert_eq!(want.len(), INPUT.len());
            for chunk in [1, 2, 3, 7] {
                assert_eq!(run(INPUT, chunk, complete), want, "chunk {chunk}");
            }
        }
    }

    #[test]
    fn fused_types() {
        assert_eq!(
            run(&["{a:1}", r#"{a:"x",b:true}"#], 1, false),
            [
                "{a:1::(int64|string),b:missing::(bool|missing)}",
                r#"{a:"x"::(int64|string),b:true::(bool|missing)}"#,
            ]
        );
        assert_eq!(
            run(&["{a:1}", r#"{a:"x"}"#], 1, true),
            [
                "{a:super(1::(int64|string),<int64>)}",
                r#"{a:super("x"::(int64|string),<string>)}"#,
            ]
        );
    }

    #[test]
    fn streams_and_done() {
        let rctx = rctx();
        let mut streams = vecs(&rctx, &["{a:1}", r#"{a:"x"}"#], 1);
        streams.extend(vecs(&rctx, &["{b:1}"], 1));
        // Two streams separated by EOS (a VecPuller has one stream, so
        // chain two).
        struct Two(Vec<Vec<Any>>);
        impl Puller for Two {
            fn pull(&mut self, done: bool) -> Result<Option<Any>> {
                if done || self.0.is_empty() {
                    return Ok(None);
                }
                if self.0[0].is_empty() {
                    self.0.remove(0);
                    return Ok(None);
                }
                Ok(Some(self.0[0].remove(0)))
            }
        }
        let b = streams.pop().unwrap();
        let parent = Box::new(Two(vec![streams, vec![b]]));
        let mut op = Fuse::new(&rctx, parent, false);
        let mut n = Vec::new();
        for _ in 0..2 {
            let mut k = 0;
            while let Some(vec) = op.pull(false).unwrap() {
                k += vec.len();
            }
            n.push(k);
        }
        // Each stream is fused on its own.
        assert_eq!(n, [2, 1]);
        assert!(op.pull(true).unwrap().is_none());
    }
}
