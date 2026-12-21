//! The infer operator (Go's `runtime/op/infer.go` and `inferer.go`).
//!
//! Infer looks at the strings in values (in records, arrays, unions and
//! options, recursively) and, for each type of value, infers whether the
//! strings at each position are all integers, floats, IP addresses,
//! networks, times or Booleans.  It then casts the values of that type to
//! the type with those strings replaced by the inferred types.
//!
//! The strings of a type's first `limit` values decide its inferred type
//! (all of its values when `limit` is 0), so values of a type are held
//! back until `limit` of them have arrived or the input ends.
//!
//! Differences from Go (see port/DIVERGENCES.md, "infer: ..."): values
//! come out in an order that doesn't depend on how the input is split into
//! vectors or on a hash map's iteration order, and an option's none adds
//! no empty string to the strings inferred from.

// Types are hash keys here as in Go: a type's hash and equality depend
// only on its immutable identity, not on the caches inside it.
#![allow(clippy::mutable_key_type)]

use std::collections::HashMap;
use std::sync::Arc;

use superdb::unique_types;
use superdb_vector::scode::{Builder, Iter, decode_option, untag};
use superdb_vector::types::{Field, Primitive, Type, TypeView, view};
use superdb_vector::{
    APPLY_NONE, Any, DynamicValueBuilder, Error as ErrorVec, new_value_builder, pick, type_at,
    value_at,
};

use crate::context::Context;
use crate::error::Result;
use crate::expr::cast::dateparse::{Parsed, parse_any};
use crate::expr::cast::strconv::{parse_bool, parse_float, parse_int, parse_ip, parse_prefix};
use crate::expr::cast::{cast, has_error};
use crate::expr::{Evaluator, SuperDefuse, apply_all};
use crate::vio::{BoxPuller, Puller};

/// Casts strings to the types they hold (Go's `Infer`).
pub struct Infer {
    rctx: Arc<Context>,
    parent: BoxPuller,
    limit: usize,
    /// The state of the current stream, or `None` before it starts.
    converter: Option<Converter>,
    defuse: SuperDefuse,
    /// Whether the last vector of the stream was returned, so the next
    /// pull returns EOS.
    need_eos: bool,
}

impl Infer {
    /// Go's `NewInfer`.  A `limit` of 0 (or less, which the compiler
    /// doesn't allow) means no limit.
    pub fn new(rctx: &Arc<Context>, parent: BoxPuller, limit: i64) -> Infer {
        Infer {
            rctx: rctx.clone(),
            parent,
            limit: usize::try_from(limit).unwrap_or(0),
            converter: None,
            defuse: SuperDefuse::new(rctx),
            need_eos: false,
        }
    }

    /// Go's `eos`: forgets the current stream.
    fn eos(&mut self) {
        self.converter = None;
        self.need_eos = false;
    }

    fn next(&mut self) -> Result<Option<Any>> {
        loop {
            let Some(vec) = self.parent.pull(false)? else {
                let converter = self.converter.as_mut().expect("converter");
                let out = converter.drain_all()?;
                if out.is_some() {
                    self.need_eos = true;
                }
                return Ok(out);
            };
            let vec = self.defuse.eval(&vec);
            let converter = self.converter.as_mut().expect("converter");
            if let Some(out) = converter.process(&vec)? {
                return Ok(Some(out));
            }
        }
    }
}

impl Puller for Infer {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        if done {
            self.eos();
            return self.parent.pull(true);
        }
        if self.need_eos {
            self.eos();
            return Ok(None);
        }
        if self.converter.is_none() {
            self.converter = Some(Converter::new(&self.rctx, self.limit));
        }
        let res = self.next();
        if !matches!(res, Ok(Some(_))) {
            // An error or EOS ends the stream.
            self.eos();
        }
        res
    }
}

/// A part of the output of one call to [`Converter::process`] or
/// [`Converter::drain_all`], in order.
enum Chunk {
    /// The values at these slots of the vector being processed, whose
    /// types have targets.
    Ready(Vec<u32>),
    /// A queue of values of one type whose target was just inferred.
    Queue(Type, Vec<Vec<u8>>),
}

/// Go's `converter`: the values held back and the inferred types of one
/// stream.
struct Converter {
    rctx: Arc<Context>,
    limit: usize,
    /// The values of each type whose target isn't known yet, in order of
    /// the types' first values.
    queues: Vec<(Type, Vec<Vec<u8>>)>,
    /// The index in `queues` of each type there.
    queued: HashMap<Type, usize>,
    /// The inferred type of each type seen, or `None` if it has no strings
    /// to infer from (so its values pass through).
    target: HashMap<Type, Option<Type>>,
    sb: Builder,
}

impl Converter {
    fn new(rctx: &Arc<Context>, limit: usize) -> Converter {
        Converter {
            rctx: rctx.clone(),
            limit,
            queues: Vec::new(),
            queued: HashMap::new(),
            target: HashMap::new(),
            sb: Builder::new(),
        }
    }

    /// Go's `process`: converts the values of `vec` whose types have
    /// targets and queues the others, converting a type's queue once it
    /// reaches the limit.  Returns the converted values, in order, or
    /// `None` if there are none.
    fn process(&mut self, vec: &Any) -> Result<Option<Any>> {
        let mut chunks: Vec<Chunk> = Vec::new();
        let mut ready: Vec<u32> = Vec::new();
        for slot in 0..vec.len() {
            let typ = type_at(vec, slot);
            if self.target.contains_key(&typ) {
                ready.push(slot);
                continue;
            }
            if !self.queued.contains_key(&typ) && Inferer::new(&typ).is_none() {
                // No strings to infer from, so the values pass through.
                self.target.insert(typ, None);
                ready.push(slot);
                continue;
            }
            let (_, body) = value_at(&mut self.sb, vec, slot);
            let body = body.to_vec();
            let k = match self.queued.get(&typ) {
                Some(&k) => k,
                None => {
                    self.queues.push((typ.clone(), Vec::new()));
                    self.queued.insert(typ.clone(), self.queues.len() - 1);
                    self.queues.len() - 1
                }
            };
            self.queues[k].1.push(body);
            if self.limit != 0 && self.queues[k].1.len() >= self.limit {
                self.rctx.err()?;
                if !ready.is_empty() {
                    chunks.push(Chunk::Ready(std::mem::take(&mut ready)));
                }
                let (typ, vals) = self.take_queue(&typ);
                self.infer(&typ, &vals);
                chunks.push(Chunk::Queue(typ, vals));
            }
        }
        if !ready.is_empty() {
            chunks.push(Chunk::Ready(ready));
        }
        Ok(self.build(vec, chunks))
    }

    /// Go's `drain` with `force` at the end of the input: infers the
    /// targets of the types still queued and converts their values, in
    /// order of the types' first values.
    fn drain_all(&mut self) -> Result<Option<Any>> {
        let mut chunks = Vec::new();
        self.queued.clear();
        for (typ, vals) in std::mem::take(&mut self.queues) {
            // The queues can get big, so we mind the context.
            self.rctx.err()?;
            self.infer(&typ, &vals);
            chunks.push(Chunk::Queue(typ, vals));
        }
        Ok(self.build(&superdb_vector::Empty::new(Type::NULL).into(), chunks))
    }

    /// Removes the queue of `typ`, keeping the order of the others.
    fn take_queue(&mut self, typ: &Type) -> (Type, Vec<Vec<u8>>) {
        let k = self.queued.remove(typ).expect("queued type");
        let q = self.queues.remove(k);
        for v in self.queued.values_mut() {
            if *v > k {
                *v -= 1;
            }
        }
        q
    }

    /// Go's `infer`: sets the target of `typ` from its values `vals`.
    fn infer(&mut self, typ: &Type, vals: &[Vec<u8>]) {
        let mut inferer = Inferer::new(typ).expect("inferer of a queued type");
        let n = if self.limit != 0 {
            vals.len().min(self.limit)
        } else {
            vals.len()
        };
        for body in &vals[..n] {
            inferer.load(typ, body);
        }
        let to = inferer.type_of(&self.rctx, typ);
        self.target.insert(typ.clone(), Some(to));
    }

    /// Converts the chunks (whose `Ready` slots are slots of `vec`) and
    /// returns their values in order, or `None` if there are none.
    fn build(&mut self, vec: &Any, chunks: Vec<Chunk>) -> Option<Any> {
        let mut b = DynamicValueBuilder::new();
        let mut n = 0;
        for chunk in chunks {
            let vec = match chunk {
                Chunk::Ready(index) => {
                    if index.len() == vec.len() as usize {
                        vec.clone()
                    } else {
                        pick(vec, &index)
                    }
                }
                Chunk::Queue(typ, vals) => {
                    let mut qb = new_value_builder(&typ);
                    for body in &vals {
                        qb.write(body);
                    }
                    qb.build(&self.rctx.sctx)
                }
            };
            n += vec.len();
            self.convert(&mut b, &vec);
        }
        if n == 0 {
            return None;
        }
        Some(b.build(&self.rctx.sctx))
    }

    /// Go's `convert`: casts the values of `vec`, whose types all have
    /// targets, to their targets and writes the results to `b`.
    fn convert(&mut self, b: &mut DynamicValueBuilder, vec: &Any) {
        let rctx = self.rctx.clone();
        let target = &self.target;
        let out = apply_all(
            APPLY_NONE,
            |vecs| match target.get(&vecs[0].typ()) {
                Some(Some(to)) => cast(&rctx, &vecs[0], to),
                _ => vecs[0].clone(),
            },
            vec![vec.clone()],
        );
        let mut ob = Builder::new();
        for slot in 0..out.len() {
            let (typ, body) = value_at(&mut ob, &out, slot);
            // A cast that failed (in whole or in part) yields an error.
            let failed = has_error(&typ)
                && matches!(self.target.get(&type_at(vec, slot)), Some(Some(to)) if typ != *to);
            if failed {
                // The input value, alone in a vector of its type.
                let (in_type, in_body) = value_at(&mut self.sb, vec, slot);
                let mut ib = new_value_builder(&in_type);
                ib.write(in_body);
                let on = ib.build(&rctx.sctx);
                let err: Any = ErrorVec::new_wrapped(
                    &rctx.sctx,
                    "inference cast failed (try larger sample size)",
                    &on,
                )
                .into();
                let (etyp, ebody) = value_at(&mut self.sb, &err, 0);
                b.write(&etyp, ebody);
                continue;
            }
            b.write(&typ, body);
        }
    }
}

/// Go's `infer` interface: what's learned about the strings at one
/// position of a type's values.
enum Inferer {
    /// Go's `inferNode`: a record (a child per field), an array or option
    /// (one child), or a union (a child per member type).  A child is
    /// `None` where there are no strings.
    Node(Vec<Option<Inferer>>),
    /// Go's `inferString`: the strings seen.
    Str(Vec<Vec<u8>>),
}

impl Inferer {
    /// Go's `newInferer`: an inferer for values of `typ`, or `None` if they
    /// have no strings (looked for in records, arrays, unions and options,
    /// but not under named types).
    fn new(typ: &Type) -> Option<Inferer> {
        superdb_vector::stack::grow(|| match view(typ) {
            TypeView::Record(fields) => {
                let children: Vec<Option<Inferer>> =
                    fields.iter().map(|f| Inferer::new(&f.ty)).collect();
                if children.iter().any(Option::is_some) {
                    Some(Inferer::Node(children))
                } else {
                    None
                }
            }
            TypeView::Array(t) | TypeView::Option(t) => {
                Inferer::new(t).map(|child| Inferer::Node(vec![Some(child)]))
            }
            TypeView::Primitive(Primitive::String) => Some(Inferer::Str(Vec::new())),
            // Go makes a node for every union, even one without strings
            // (whose type then infers to itself).
            TypeView::Union(types) => Some(Inferer::Node(types.iter().map(Inferer::new).collect())),
            _ => None,
        })
    }

    /// Go's `load`: adds the strings of the value of type `typ` with body
    /// `body`.
    fn load(&mut self, typ: &Type, body: &[u8]) {
        superdb_vector::stack::grow(|| match self {
            Inferer::Str(strs) => strs.push(body.to_vec()),
            Inferer::Node(children) => match view(typ) {
                TypeView::Record(fields) => {
                    let mut it = Iter::new(body);
                    for (f, child) in fields.iter().zip(children.iter_mut()) {
                        let elem = it.next_body();
                        if let Some(child) = child {
                            child.load(&f.ty, elem);
                        }
                    }
                }
                TypeView::Array(inner) => {
                    let mut it = Iter::new(body);
                    while !it.done() {
                        let elem = it.next_body();
                        if let Some(child) = &mut children[0] {
                            child.load(inner, elem);
                        }
                    }
                }
                TypeView::Union(types) => {
                    let (tag, elem) = untag(body);
                    if let (Some(inner), Some(Some(child))) =
                        (types.get(tag), children.get_mut(tag))
                    {
                        child.load(inner, elem);
                    }
                }
                TypeView::Option(inner) => {
                    // A none has no strings.  (Go loads an empty string for
                    // it, which keeps every string from being inferred.)
                    if let (Some(elem), Some(child)) = (decode_option(body), &mut children[0]) {
                        child.load(inner, elem);
                    }
                }
                _ => {}
            },
        })
    }

    /// Go's `typeof`: `typ` with each string type replaced by the type
    /// inferred for it.
    fn type_of(&self, rctx: &Context, typ: &Type) -> Type {
        superdb_vector::stack::grow(|| match self {
            Inferer::Str(strs) => infer_strings(rctx, strs).unwrap_or_else(|| typ.clone()),
            Inferer::Node(children) => {
                let sctx = &rctx.sctx;
                let child_type = |k: usize, t: &Type| match children.get(k) {
                    Some(Some(child)) => child.type_of(rctx, t),
                    _ => t.clone(),
                };
                match view(typ) {
                    TypeView::Record(fields) => {
                        let fields = fields
                            .iter()
                            .enumerate()
                            .map(|(k, f)| Field::new(&f.name, child_type(k, &f.ty)))
                            .collect();
                        sctx.lookup_type_record(fields)
                            .expect("fields of a record type are unique")
                    }
                    TypeView::Array(t) => sctx.lookup_type_array(&child_type(0, t)),
                    TypeView::Union(types) => {
                        let types: Vec<Type> = types
                            .iter()
                            .enumerate()
                            .map(|(k, t)| child_type(k, t))
                            .collect();
                        let mut types = unique_types(types);
                        if types.len() == 1 {
                            return types.pop().unwrap();
                        }
                        // An inferred member is a member or a primitive,
                        // so it's never a union.
                        sctx.lookup_type_union(&types)
                            .expect("inferred union members aren't unions")
                    }
                    TypeView::Option(t) => sctx.lookup_type_option(&child_type(0, t)),
                    _ => typ.clone(),
                }
            }
        })
    }
}

/// Go's `inferString.typeof`: the type that all of `strs` are values of,
/// trying int64, float64, ip, net, timestamp and bool in turn, or `None`
/// if it's none of them.  (An empty list is all of them, so it gives
/// int64, as in Go.)
fn infer_strings(rctx: &Context, strs: &[Vec<u8>]) -> Option<Type> {
    let all = |f: fn(&[u8]) -> bool| strs.iter().all(|s| f(s));
    if all(|s| parse_int(s, 64).is_some()) {
        return Some(Type::INT64);
    }
    if all(|s| parse_float(s).is_some()) {
        return Some(Type::FLOAT64);
    }
    if all(|s| parse_ip(s).is_some()) {
        return Some(Type::IP);
    }
    if all(|s| parse_prefix(s).is_some()) {
        return Some(Type::NET);
    }
    if is_time(rctx, strs) {
        return Some(Type::TIMESTAMP);
    }
    if all(|s| parse_bool(s).is_some()) {
        return Some(Type::BOOL);
    }
    None
}

/// Go's `inferString.isTime`: true if `dateparse.ParseAny` parses all of
/// `strs`.  If none fails but one has a layout whose parsing isn't ported,
/// the query fails as unsupported.
fn is_time(rctx: &Context, strs: &[Vec<u8>]) -> bool {
    let mut unsupported = false;
    for s in strs {
        match parse_any(s) {
            Parsed::Fail => return false,
            Parsed::Unsupported => unsupported = true,
            Parsed::Time(_) | Parsed::Overflow => {}
        }
    }
    if unsupported {
        rctx.unsupported("inferring a time from a string in this layout");
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op::testing::rctx;
    use crate::vio::VecPuller;
    use superdb_vector::{from_values, to_values};

    /// The output of `infer limit` on `texts` (in SUP) split into vectors
    /// of `chunk` values, as SUP.
    fn run(texts: &[&str], chunk: usize, limit: i64) -> Vec<String> {
        let rctx = rctx();
        let vals: Vec<superdb::Value> = texts
            .iter()
            .map(|t| superdb::sup::parse_value(&rctx.sctx, t).unwrap())
            .collect();
        let vecs = vals
            .chunks(chunk)
            .map(|c| from_values(&rctx.sctx, c).unwrap())
            .collect();
        let mut op = Infer::new(&rctx, Box::new(VecPuller::new(vecs)), limit);
        let mut out = Vec::new();
        while let Some(vec) = op.pull(false).unwrap() {
            for v in to_values(&vec).unwrap() {
                out.push(superdb::sup::format_value(&v));
            }
        }
        out
    }

    const INPUT: &[&str] = &[
        r#"{a:"1"}"#,
        r#"{b:"x"}"#,
        r#"{a:"2"}"#,
        "{n:1}",
        r#"{a:"3"}"#,
        r#"{b:"10.0.0.1"}"#,
        r#"{a:"z"}"#,
        r#"["true","false"]"#,
        r#"{a:"4"}"#,
        "{n:2}",
    ];

    #[test]
    fn batch_boundaries() {
        for limit in [0, 1, 2, 3, 100] {
            let want = run(INPUT, INPUT.len(), limit);
            assert_eq!(want.len(), INPUT.len());
            for chunk in [1, 2, 3, 4] {
                assert_eq!(
                    run(INPUT, chunk, limit),
                    want,
                    "limit {limit} chunk {chunk}"
                );
            }
        }
    }

    #[test]
    fn order() {
        // Values whose types have no strings pass through at once, and
        // the others come out when their type's queue reaches the limit
        // or at the end, in order of the types' first values.
        assert_eq!(
            run(INPUT, 1, 2),
            [
                "{a:1}",
                "{a:2}",
                "{n:1}",
                "{a:3}",
                r#"{b:"x"}"#,
                r#"{b:"10.0.0.1"}"#,
                r#"error({message:"inference cast failed (try larger sample size)",on:{a:"z"}})"#,
                "{a:4}",
                "{n:2}",
                "[true,false]",
            ]
        );
    }

    #[test]
    fn option_none_has_no_string() {
        // (Go loads an empty string for the none, so x stays a string.)
        assert_eq!(
            run(&[r#"{x?:"1"}"#, "{x?:none::string}", r#"{x?:"2"}"#], 3, 0),
            ["{x?:1}", "{x?:none::int64}", "{x?:2}"]
        );
    }
}
