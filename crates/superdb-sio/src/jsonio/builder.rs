//! Building super-structured values from JSON (the typing rules of Go's
//! `sio/jsonio/jsonvec`: `builder.go`, `record.go`, `array.go`, `map.go`,
//! `union.go` and `materialize.go`).
//!
//! Go's builder fuses a batch of JSON values into vectors with super types
//! and per-value subtypes, which writers defuse back to the type of each
//! value.  The Rust builder builds each value with that type directly:
//!
//! * null, true/false, an integer that fits in int64, any other number, and
//!   a string are `null`, `bool`, `int64`, `float64` and `string` (in
//!   Unicode NFC);
//! * an object is a record with its keys as fields, in order, or, at a map
//!   path (see [`MapPaths`]), a `map{string:T}` with its entries sorted
//!   as Go sorts the entries of a map value;
//! * an array is `[T]`, and a map's value type is `T`, where `T` is the
//!   union of the types of the elements (one type is that type, and no
//!   elements is `none`).
//!
//! A key that repeats in an object is an error.  The vectorized parts of
//! `jsonvec` (and its projection builder) are deferred to the runtime.

use std::collections::HashSet;

use superdb::{Context, Type, Value};

use super::mappaths::{MapPaths, PathNode, Stats};
use super::{Error, go_quote};
use crate::sonic::visitor::Visitor;

/// A container being built.
enum Frame<'m> {
    Array {
        elems: Vec<Value>,
        node: Option<&'m PathNode>,
        stats: usize,
    },
    /// A record or (`is_map`) a map.
    Object {
        is_map: bool,
        /// The fields, with keys converted by `to_string`.
        fields: Vec<(String, Value)>,
        /// The keys, once there are enough of them to be worth hashing.
        seen: Option<HashSet<String>>,
        /// The current key as read, for map detection.
        key: Vec<u8>,
        /// The current key converted by `to_string`.
        name: String,
        node: Option<&'m PathNode>,
        stats: usize,
    },
}

/// Builds the values of a batch.  It implements the visitor that the
/// parser calls for each value.
pub(crate) struct Builder<'m> {
    /// The context the types of arrays and maps are created in.
    sctx: &'m Context,
    maps: Option<&'m PathNode>,
    /// The detection statistics, kept only when reading maps.
    stats: Option<Stats>,
    stack: Vec<Frame<'m>>,
    values: Vec<Value>,
}

/// The number of keys an object has before its duplicate check hashes
/// them.
const SEEN_MIN: usize = 16;

impl<'m> Builder<'m> {
    /// Returns a builder that builds the objects at the paths in `maps` as
    /// maps.  With `maps`, it also keeps the statistics for detecting more
    /// maps.
    pub fn new(sctx: &'m Context, maps: Option<&'m MapPaths>) -> Builder<'m> {
        Builder {
            sctx,
            maps: maps.and_then(|m| m.root.as_ref()),
            stats: maps.map(|_| Stats::new()),
            stack: Vec::new(),
            values: Vec::new(),
        }
    }

    pub fn into_values(self) -> Vec<Value> {
        self.values
    }

    pub fn stats(&self) -> Option<&Stats> {
        self.stats.as_ref()
    }

    /// The map path node and statistics node of the value about to begin.
    fn child(&mut self) -> (Option<&'m PathNode>, usize) {
        match self.stack.last() {
            None => (self.maps, 0),
            Some(Frame::Array { node, stats, .. }) => {
                let node = node.and_then(PathNode::elem);
                let stats = match &mut self.stats {
                    Some(s) => s.elem(*stats),
                    None => 0,
                };
                (node, stats)
            }
            Some(Frame::Object {
                is_map,
                key,
                node,
                stats,
                ..
            }) => {
                let node = node.and_then(|n| n.field(key));
                let stats = match &mut self.stats {
                    Some(s) if *is_map => s.val(*stats),
                    Some(s) => s.field(*stats, key),
                    None => 0,
                };
                (node, stats)
            }
        }
    }

    /// Adds a completed value to its container or to the batch.
    fn attach(&mut self, v: Value) {
        match self.stack.last_mut() {
            None => self.values.push(v),
            Some(Frame::Array { elems, .. }) => elems.push(v),
            Some(Frame::Object { fields, name, .. }) => fields.push((std::mem::take(name), v)),
        }
    }
}

impl Visitor for Builder<'_> {
    type Error = Error;

    fn on_null(&mut self) -> Result<(), Error> {
        self.attach(Value::Null);
        Ok(())
    }

    fn on_bool(&mut self, v: bool) -> Result<(), Error> {
        self.attach(Value::Bool(v));
        Ok(())
    }

    fn on_string(&mut self, v: &[u8]) -> Result<(), Error> {
        // Go's jsonvec.String.OnString puts strings (but not keys) in NFC.
        let s = to_string(v);
        let s = match superdb::nfc(&s) {
            std::borrow::Cow::Borrowed(_) => s,
            std::borrow::Cow::Owned(n) => n,
        };
        self.attach(Value::String(s));
        Ok(())
    }

    fn on_int64(&mut self, v: i64) -> Result<(), Error> {
        self.attach(Value::Int64(v));
        Ok(())
    }

    fn on_float64(&mut self, v: f64) -> Result<(), Error> {
        self.attach(Value::Float64(v));
        Ok(())
    }

    fn on_object_begin(&mut self) -> Result<(), Error> {
        let (node, stats) = self.child();
        let is_map = node.is_some_and(PathNode::is_map);
        if !is_map && let Some(s) = &mut self.stats {
            s.nodes[stats].rows += 1;
        }
        self.stack.push(Frame::Object {
            is_map,
            fields: Vec::new(),
            seen: None,
            key: Vec::new(),
            name: String::new(),
            node,
            stats,
        });
        Ok(())
    }

    fn on_object_key(&mut self, name: &[u8]) -> Result<(), Error> {
        let Some(Frame::Object {
            is_map,
            fields,
            seen,
            key,
            name: converted,
            stats,
            ..
        }) = self.stack.last_mut()
        else {
            unreachable!("key outside an object")
        };
        // Duplicates are checked after conversion: Go keeps invalid UTF-8,
        // so "\xff" and "\xfe" are distinct keys in Go but both become
        // U+FFFD here (see port/DIVERGENCES.md).
        let conv = to_string(name);
        let dup = match seen {
            Some(seen) => !seen.insert(conv.clone()),
            None => {
                let dup = fields.iter().any(|(k, _)| *k == conv);
                if !dup && fields.len() + 1 >= SEEN_MIN {
                    let mut set: HashSet<String> = fields.iter().map(|(k, _)| k.clone()).collect();
                    set.insert(conv.clone());
                    *seen = Some(set);
                }
                dup
            }
        };
        if let Some(s) = &mut self.stats
            && !*is_map
        {
            // Go's Record.Field adds the key to the record's keys before
            // its duplicate check.
            s.field(*stats, name);
        }
        if dup {
            return Err(Error::new(format!("duplicate field {}", go_quote(name))));
        }
        if let Some(s) = &mut self.stats
            && !*is_map
        {
            s.nodes[*stats].present += 1;
        }
        *key = name.to_vec();
        *converted = conv;
        Ok(())
    }

    fn on_object_end(&mut self) -> Result<(), Error> {
        let Some(Frame::Object { is_map, fields, .. }) = self.stack.pop() else {
            unreachable!("object end outside an object")
        };
        let v = if is_map {
            let mut fields = fields;
            normalize_map(&mut fields);
            let (keys, vals): (Vec<String>, Vec<Value>) = fields.into_iter().unzip();
            let (typ, vals) = elements(self.sctx, vals);
            let entries = keys.into_iter().map(Value::String).zip(vals).collect();
            Value::Map(Type::STRING, typ, entries)
        } else {
            Value::Record(fields.into_iter().collect())
        };
        self.attach(v);
        Ok(())
    }

    fn on_array_begin(&mut self) -> Result<(), Error> {
        let (node, stats) = self.child();
        self.stack.push(Frame::Array {
            elems: Vec::new(),
            node,
            stats,
        });
        Ok(())
    }

    fn on_array_end(&mut self) -> Result<(), Error> {
        let Some(Frame::Array { elems, .. }) = self.stack.pop() else {
            unreachable!("array end outside an array")
        };
        let (typ, elems) = elements(self.sctx, elems);
        self.attach(Value::Array(typ, elems));
        Ok(())
    }
}

/// The type of the first JSON value in `json` as the value reader reads it
/// (without map paths), in `sctx`.
pub fn value_type(sctx: &Context, json: &[u8]) -> Result<Type, Error> {
    let mut b = Builder::new(sctx, None);
    crate::sonic::visitor::preorder(json, &mut b)?;
    let v = b.values.pop().expect("a value");
    Ok(v.typ(sctx))
}

/// Returns the element type of an array or map with values `vals` (the
/// union of their types, or `none` for no values) and the values as
/// elements of that type (in union values if it's a union).
pub(crate) fn elements(sctx: &Context, vals: Vec<Value>) -> (Type, Vec<Value>) {
    if vals.is_empty() {
        return (Type::NONE, vals);
    }
    let typ = sctx
        .unique_union(vals.iter().map(|v| v.typ(sctx)))
        .expect("union of value types");
    if !matches!(typ, Type::Union(_)) {
        return (typ, vals);
    }
    let vals = vals
        .into_iter()
        .map(|v| Value::Union(typ.clone(), Box::new(v)))
        .collect();
    (typ, vals)
}

/// Sorts the entries of a map as Go's `super.NormalizeMap` does when it
/// serializes a map vector: by the bytes of each key's encoding (its
/// length as a uvarint, then its bytes).  Keys are unique.
fn normalize_map(entries: &mut [(String, Value)]) {
    fn encoding(k: &str) -> Vec<u8> {
        let k = k.as_bytes();
        let mut b = Vec::with_capacity(k.len() + 2);
        let mut n = k.len() as u64;
        while n >= 0x80 {
            b.push(n as u8 | 0x80);
            n >>= 7;
        }
        b.push(n as u8);
        b.extend_from_slice(k);
        b
    }
    entries.sort_by_cached_key(|(k, _)| encoding(k));
}

/// Converts the bytes of a JSON string to a string.  Go keeps invalid UTF-8
/// in strings, but a `superdb::Value` string can't hold it, so each byte of
/// an invalid sequence becomes U+FFFD, as Go's formatters show it (see
/// port/DIVERGENCES.md).
pub fn to_string(b: &[u8]) -> String {
    match std::str::from_utf8(b) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let mut out = String::with_capacity(b.len() + 2);
            let mut rest = b;
            while !rest.is_empty() {
                let (c, n) = super::decode_rune(rest);
                out.push(c.unwrap_or(char::REPLACEMENT_CHARACTER));
                rest = &rest[n..];
            }
            out
        }
    }
}
