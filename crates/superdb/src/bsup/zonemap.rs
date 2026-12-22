//! Zone maps: the least and greatest values of the fields of each column
//! frame of a super frame, which let a reader skip the frames that can't
//! hold what a query is looking for.
//!
//! The zone maps section of a super footer is a column frame with a value
//! for each column frame of the super frame, in order:
//!
//! ```text
//! {offset:uint64,min:{...},max:{...}}
//! ```
//!
//! `offset` is the offset of the frame from the start of its super frame,
//! and `min` and `max` are records with a field for each path of the
//! frame's values that has bounds (nested as the paths are), sorted by
//! name, whose values are the least and greatest values at the path in the
//! frame.  A path's type is the type of its bounds, or the union of their
//! types if they differ between frames, with `missing` for the frames that
//! have no bounds for the path.  Bounds are kept for numbers, strings,
//! bytes, UUIDs, addresses, enums (as the indexes of their symbols), and
//! type values (only where a frame has more than one at the path, all the
//! same type, which SuperDB writes as a const vector), inside records, unions, options, named types, errors, and super types,
//! but not inside arrays, sets, or maps.  If the values themselves have
//! bounds (e.g., some are numbers), `min` and `max` are those bounds
//! instead of records, and if nothing has bounds, they're `missing`.
//!
//! A reader may only skip a frame when its bounds rule out a match.
//! Leaving out a path's bounds altogether is safe (a missing bound never
//! rules a frame out), but leaving out the bounds of only some of the
//! values at a path isn't: a frame whose bounded values all miss a literal
//! may still hold an unbounded value that matches it.  Bools, nulls and
//! type values have no bounds (except type values as above), but they
//! never compare true with the literals a pruner prunes on (numbers,
//! strings, bytes, UUIDs, addresses), and neither do enums, errors,
//! records, arrays, sets or maps.  A value of `super(all)` (e.g., `7::any`)
//! has no bounds but may hold any value, so a frame with one at a path
//! can't be pruned on the path, whatever the other values' bounds: see
//! [`bounds_cover`], which a reader checks against the super frame's fused
//! type.  (SuperDB's writers, Go's and this one, write those bounds the
//! same way.)  Floats are bounded with NaN greater than every number, and
//! networks as [`compare_nets`] orders them.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::net::IpAddr;

use crate::context::Context;
use crate::types::{compare_types, Primitive, Type};
use crate::value::Value;

/// Strings and bytes longer than this are cut to it in a zone map.
const MAX_BYTES: usize = 32;

/// The bounds at a path of a frame's values, or the paths below it.
#[derive(Default)]
struct Node {
    bounds: Option<(Value, Value)>,
    children: Vec<(String, Node)>,
}

/// Nodes are dropped iteratively, so the nodes of deeply nested paths
/// don't overflow the stack.
impl Drop for Node {
    fn drop(&mut self) {
        let mut nodes = std::mem::take(&mut self.children);
        while let Some((_, mut node)) = nodes.pop() {
            nodes.append(&mut node.children);
        }
    }
}

/// The bounds at a path in each frame that has them.
#[derive(Default)]
struct PathBounds {
    frames: Vec<usize>,
    mins: Vec<Value>,
    maxs: Vec<Value>,
}

/// Builds the zone maps of a super frame (Go's `ZoneMapBuilder`).
#[derive(Default)]
pub struct ZoneMaps {
    /// The context of the types of the zone maps.
    sctx: Context,
    /// The offset of each frame.
    offsets: Vec<u64>,
    /// The bounds of the current frame.
    frame: Option<Node>,
    index: HashMap<Vec<String>, usize>,
    paths: Vec<(Vec<String>, PathBounds)>,
}

impl ZoneMaps {
    /// Returns zone maps whose types are in `sctx`.
    pub fn new(sctx: &Context) -> ZoneMaps {
        ZoneMaps {
            sctx: sctx.clone(),
            ..ZoneMaps::default()
        }
    }

    /// Widens the bounds at `path` in the current frame to include `min`
    /// and `max`.
    pub fn collect(&mut self, path: &[String], min: Value, max: Value) {
        let mut node = self.frame.get_or_insert_with(Node::default);
        for name in path {
            let k = match node.children.iter().position(|(n, _)| n == name) {
                Some(k) => k,
                None => {
                    node.children.push((name.clone(), Node::default()));
                    node.children.len() - 1
                }
            };
            node = &mut node.children[k].1;
        }
        match &mut node.bounds {
            None => node.bounds = Some((min, max)),
            Some((lo, hi)) => {
                if compare_values(&self.sctx, &min, lo) == Ordering::Less {
                    *lo = min;
                }
                if compare_values(&self.sctx, &max, hi) == Ordering::Greater {
                    *hi = max;
                }
            }
        }
    }

    /// Ends the current frame, which is at `offset` in its super frame.
    pub fn end_frame(&mut self, offset: u64) {
        if let Some(root) = self.frame.take() {
            let frame = self.offsets.len();
            self.end_node(root, &mut Vec::new(), frame);
        }
        self.offsets.push(offset);
    }

    fn end_node(&mut self, mut node: Node, path: &mut Vec<String>, frame: usize) {
        crate::stack::grow(|| self.end_node1(&mut node, path, frame))
    }

    fn end_node1(&mut self, node: &mut Node, path: &mut Vec<String>, frame: usize) {
        // A path with bounds is a column, and what's below it is dropped.
        if let Some((min, max)) = node.bounds.take() {
            let k = match self.index.get(path) {
                Some(&k) => k,
                None => {
                    self.index.insert(path.clone(), self.paths.len());
                    self.paths.push((path.clone(), PathBounds::default()));
                    self.paths.len() - 1
                }
            };
            let bounds = &mut self.paths[k].1;
            bounds.frames.push(frame);
            bounds.mins.push(truncate_min(min));
            bounds.maxs.push(truncate_max(max));
            return;
        }
        for (name, child) in std::mem::take(&mut node.children) {
            path.push(name);
            self.end_node(child, path, frame);
            path.pop();
        }
    }

    /// Returns the zone map of each frame, or `None` if there are no
    /// frames.
    pub fn build(mut self) -> Option<Vec<Value>> {
        let n = self.offsets.len();
        if n == 0 {
            return None;
        }
        // A path below a column (in any frame) is dropped.  A path sorts
        // before the paths below it.
        self.paths.sort_by(|a, b| a.0.cmp(&b.0));
        let mut kept: Vec<(Vec<String>, Vec<Value>, Vec<Value>)> = Vec::new();
        for (path, bounds) in self.paths {
            if let Some((last, _, _)) = kept.last() {
                if path.len() > last.len() && path[..last.len()] == last[..] {
                    continue;
                }
            }
            let mins = column(&self.sctx, &bounds.frames, bounds.mins, n);
            let maxs = column(&self.sctx, &bounds.frames, bounds.maxs, n);
            kept.push((path, mins, maxs));
        }
        let mut out = Vec::with_capacity(n);
        for (frame, &offset) in self.offsets.iter().enumerate() {
            let (min, max) = match kept.first() {
                None => (Value::Missing, Value::Missing),
                // The values themselves have bounds.
                Some((path, mins, maxs)) if path.is_empty() => {
                    (mins[frame].clone(), maxs[frame].clone())
                }
                Some(_) => {
                    let paths: Vec<&[String]> = kept.iter().map(|k| &k.0[..]).collect();
                    let mins: Vec<&Value> = kept.iter().map(|k| &k.1[frame]).collect();
                    let maxs: Vec<&Value> = kept.iter().map(|k| &k.2[frame]).collect();
                    (nest(&paths, &mins, 0), nest(&paths, &maxs, 0))
                }
            };
            out.push(Value::record([
                ("offset", Value::Uint64(offset)),
                ("min", min),
                ("max", max),
            ]));
        }
        Some(out)
    }
}

/// Returns the value of each of `n` frames at a path, given the bounds
/// `vals` of the frames `frames` that have them.  The values have one
/// type: that of the bounds, or a union of their types, with `missing` for
/// the frames that have none.
fn column(sctx: &Context, frames: &[usize], vals: Vec<Value>, n: usize) -> Vec<Value> {
    let mut types: Vec<Type> = Vec::new();
    for v in &vals {
        let ty = v.typ(sctx);
        if !types.contains(&ty) {
            types.push(ty);
        }
    }
    let absent = frames.len() < n;
    if types.len() == 1 && !absent {
        return vals;
    }
    if absent {
        types.push(Type::MISSING);
    }
    let union = sctx.must_lookup_type_union(&types);
    let mut out = vec![Value::Union(union.clone(), Box::new(Value::Missing)); n];
    for (&frame, v) in frames.iter().zip(vals) {
        out[frame] = Value::Union(union.clone(), Box::new(v));
    }
    out
}

/// Returns the record of the values `vals` at the sorted `paths`, from
/// the names at `depth` of the paths on down.
fn nest(paths: &[&[String]], vals: &[&Value], depth: usize) -> Value {
    crate::stack::grow(|| {
        let mut fields = Vec::new();
        let mut k = 0;
        while k < paths.len() {
            let name = &paths[k][depth];
            if paths[k].len() == depth + 1 {
                fields.push((name.clone(), vals[k].clone()));
                k += 1;
                continue;
            }
            // The paths with this name are together since they're sorted.
            let end = k + paths[k..].iter().take_while(|p| p[depth] == *name).count();
            fields.push((name.clone(), nest(&paths[k..end], &vals[k..end], depth + 1)));
            k = end;
        }
        Value::Record(fields)
    })
}

/// A number as SuperDB compares numbers of different types.
enum Number {
    Int(i64),
    Uint(u64),
    Float(f64),
}

fn number(v: &Value) -> Option<Number> {
    Some(match v {
        Value::Uint8(x) => Number::Uint(u64::from(*x)),
        Value::Uint16(x) => Number::Uint(u64::from(*x)),
        Value::Uint32(x) => Number::Uint(u64::from(*x)),
        Value::Uint64(x) => Number::Uint(*x),
        Value::Int8(x) => Number::Int(i64::from(*x)),
        Value::Int16(x) => Number::Int(i64::from(*x)),
        Value::Int32(x) => Number::Int(i64::from(*x)),
        Value::Int64(x) | Value::Duration(x) | Value::Timestamp(x) => Number::Int(*x),
        Value::Float16(x) | Value::Float32(x) => Number::Float(f64::from(*x)),
        Value::Float64(x) => Number::Float(*x),
        _ => return None,
    })
}

/// Compares bounds in SuperDB's order of values: numbers by value
/// whatever their types, other values of different types by type, and
/// values of the same type by value.  (The bounds are never null.)
fn compare_values(sctx: &Context, a: &Value, b: &Value) -> Ordering {
    use Number::{Float, Int, Uint};
    if let (Some(x), Some(y)) = (number(a), number(b)) {
        let float = |n: &Number| match *n {
            Int(v) => v as f64,
            Uint(v) => v as f64,
            Float(v) => v,
        };
        return match (&x, &y) {
            // As super's compareNumbers: NaN is greater than every other
            // number and equal to NaN.
            (Float(_), _) | (_, Float(_)) => compare_floats(float(&x), float(&y)),
            (Int(x), Int(y)) => x.cmp(y),
            (Uint(x), Uint(y)) => x.cmp(y),
            (Int(x), Uint(y)) => u64::try_from(*x).map_or(Ordering::Less, |x| x.cmp(y)),
            (Uint(x), Int(y)) => u64::try_from(*y).map_or(Ordering::Greater, |y| x.cmp(&y)),
        };
    }
    let (ta, tb) = (a.typ(sctx), b.typ(sctx));
    if ta != tb {
        return compare_types(&ta, &tb);
    }
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::String(x), Value::String(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Value::Bytes(x), Value::Bytes(y)) => x.cmp(y),
        // IPv4 addresses are before IPv6 addresses.
        (Value::Ip(x), Value::Ip(y)) => x.is_ipv6().cmp(&y.is_ipv6()).then_with(|| x.cmp(y)),
        (Value::Net(xa, xp), Value::Net(ya, yp)) => compare_nets((xa, *xp), (ya, *yp)),
        _ => {
            let (mut x, mut y) = (Vec::new(), Vec::new());
            let _ = (a.encode_body(&mut x), b.encode_body(&mut y));
            x.cmp(&y)
        }
    }
}

/// Compares floats as super's coerce.CompareFloats does: NaN is greater
/// than every other value and equal to NaN, and otherwise the usual order,
/// in which -0 equals 0.
pub(crate) fn compare_floats(a: f64, b: f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (false, false) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
        (a_nan, b_nan) => a_nan.cmp(&b_nan),
    }
}

/// Compares networks, each an address and the length of its prefix, as
/// SuperDB does (Go 1.27's `netip.Prefix.Compare`): by the address masked
/// by the prefix (so by address family first, IPv4 before IPv6), then by
/// the length of the prefix, then by the address itself.
pub fn compare_nets(a: (&IpAddr, u8), b: (&IpAddr, u8)) -> Ordering {
    masked(a.0, a.1)
        .cmp(&masked(b.0, b.1))
        .then(a.1.cmp(&b.1))
        .then_with(|| a.0.cmp(b.0))
}

/// Returns `addr` with all but its first `bits` bits cleared.
fn masked(addr: &IpAddr, bits: u8) -> IpAddr {
    // The mask of the first `bits` of `len` bits, in the low bits of a u128.
    let mask = |len: u32| {
        let bits = u32::from(bits).min(len);
        let host = if bits == len {
            0
        } else {
            (u128::MAX >> (128 - len)) >> bits
        };
        !host
    };
    match addr {
        IpAddr::V4(a) => IpAddr::V4((u32::from(*a) & mask(32) as u32).into()),
        IpAddr::V6(a) => IpAddr::V6((u128::from(*a) & mask(128)).into()),
    }
}

/// Returns the index of the start of the character of `s` that the byte
/// at `k` is in.
fn char_boundary(s: &str, mut k: usize) -> usize {
    while !s.is_char_boundary(k) {
        k -= 1;
    }
    k
}

/// Returns a lower bound of `v` that's no longer than a zone map allows.
fn truncate_min(v: Value) -> Value {
    match &v {
        Value::String(s) if s.len() > MAX_BYTES => {
            Value::String(s[..char_boundary(s, MAX_BYTES)].to_string())
        }
        Value::Bytes(b) if b.len() > MAX_BYTES => Value::Bytes(b[..MAX_BYTES].to_vec()),
        _ => v,
    }
}

/// Returns an upper bound of `v` that's no longer than a zone map allows:
/// what's cut off is made up for by incrementing the last character or
/// byte that can be incremented.  If none can be, the bound is `v`.
fn truncate_max(v: Value) -> Value {
    match &v {
        Value::String(s) if s.len() > MAX_BYTES => {
            let prefix = &s[..char_boundary(s, MAX_BYTES)];
            for (k, c) in prefix.char_indices().rev() {
                // The character after the last one before the surrogates
                // is the first one after them.
                let next = match c as u32 + 1 {
                    0xd800 => 0xe000,
                    n => n,
                };
                if let Some(next) = char::from_u32(next) {
                    let mut out = prefix[..k].to_string();
                    out.push(next);
                    return Value::String(out);
                }
            }
            v
        }
        Value::Bytes(b) if b.len() > MAX_BYTES => {
            match b[..MAX_BYTES].iter().rposition(|&x| x != 0xff) {
                Some(k) => {
                    let mut out = b[..=k].to_vec();
                    out[k] += 1;
                    Value::Bytes(out)
                }
                None => v,
            }
        }
        _ => v,
    }
}

/// Whether the zone maps of a super frame whose fused type is `typ` bound
/// every value at `path` (a path from the root of each value) that a
/// pruned-on comparison with a literal might be true of, so a pruner may
/// rule frames out by the bounds there.  The values of `super(all)` aren't
/// bounded, nor are those of the primitive types this doesn't know to be
/// (e.g., dates), so a path that may hold them isn't covered.  If
/// `containers`, a container (record, array, set or map) at the path may
/// match too, e.g., `[1,2]` in `x in [1,2]`, and it has no bounds of its
/// own, so a path that may hold one isn't covered either.  Values below the
/// path don't matter then.
pub fn bounds_cover(typ: &Type, path: &[String], containers: bool) -> bool {
    crate::stack::grow(|| match typ.under() {
        Type::Primitive(p) => !path.is_empty() || covered_primitive(*p),
        Type::Record(fields) => match path.split_first() {
            None => !containers && fields.iter().all(|f| bounds_cover(&f.ty, &[], false)),
            Some((name, rest)) => fields
                .iter()
                .find(|f| f.name == *name)
                .map_or(true, |f| bounds_cover(&f.ty, rest, containers)),
        },
        Type::Union(members) => members.iter().all(|m| bounds_cover(m, path, containers)),
        Type::Super(t) => **t != Type::ALL && bounds_cover(t, path, containers),
        // The bounds of the values of options and errors are kept.
        Type::Option(t) | Type::Error(t) => bounds_cover(t, path, containers),
        // A path into one of these finds no value, and neither the values
        // of an enum nor those inside these compare true with a literal.
        Type::Array(_) | Type::Set(_) | Type::Map(_) => !path.is_empty() || !containers,
        Type::Enum(_) => true,
        Type::Named(_) | Type::Ref(_) | Type::Decimal(_) => false,
    })
}

/// [`bounds_cover`] for every field of the values of type `typ`, which
/// are records (or of `typ` itself if they aren't).
pub fn bounds_cover_all(typ: &Type, containers: bool) -> bool {
    match typ.under() {
        Type::Record(fields) => fields.iter().all(|f| bounds_cover(&f.ty, &[], containers)),
        _ => bounds_cover(typ, &[], containers),
    }
}

/// Whether the values of `p` are all bounded in zone maps, or never
/// compare true with the literals a pruner prunes on.
fn covered_primitive(p: Primitive) -> bool {
    use Primitive as P;
    matches!(
        p,
        P::Uint8
            | P::Uint16
            | P::Uint32
            | P::Uint64
            | P::Int8
            | P::Int16
            | P::Int32
            | P::Int64
            | P::Duration
            | P::Timestamp
            | P::Timestamp0
            | P::Timestamp3
            | P::Timestamp6
            | P::TimestampNtz0
            | P::TimestampNtz3
            | P::TimestampNtz6
            | P::TimestampNtz
            | P::Float16
            | P::Float32
            | P::Float64
            | P::Bytes
            | P::String
            | P::Uuid
            | P::Ip
            | P::Net
            | P::Bool
            | P::Type
            | P::Null
            | P::Missing
            | P::None
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The type `t` (a SUP type).
    fn typ(sctx: &Context, t: &str) -> Type {
        match &crate::sup::parse_value(sctx, &format!("<{t}>")).unwrap() {
            Value::Type(t) => t.clone(),
            v => panic!("{v:?}"),
        }
    }

    #[test]
    fn bounds_cover_paths() {
        let sctx = Context::new();
        let cover = |t: &str, p: &[&str]| bounds_cover(&typ(&sctx, t), &path(p), true);
        let cmp_cover = |t: &str, p: &[&str]| bounds_cover(&typ(&sctx, t), &path(p), false);
        // Bounded types, and types that never compare true with a literal
        // pruned on (bools, nulls, type values, enums), or a path into a
        // container.
        for t in [
            "{x:int64}",
            "{x:super(int64|bool)}",
            "{x:int64|string|null}",
            "{x:super(int64|missing)}",
            "{x:enum(a,b)}",
            "{x:error(int64)}",
            "{y:super(all)}",
        ] {
            assert!(cover(t, &["x"]), "{t}");
        }
        // A container at the path may equal an `in` literal, but never
        // compares true with a primitive one.
        for t in [
            "{x:[int64]}",
            "{x:set[int64]}",
            "{x:map{int64:int64}}",
            "{x:{a:int64}}",
        ] {
            assert!(!cover(t, &["x"]), "{t}");
            assert!(cmp_cover(t, &["x"]), "{t}");
        }
        assert!(!cover("{x:super(int64|[int64])}", &["x"]));
        assert!(cmp_cover("{x:super(int64|[int64])}", &["x"]));
        assert!(!cover("{x:int64|{a:int64}}", &["x"]));
        // Without containers, a record's fields must still be covered.
        assert!(!cmp_cover("{x:super(int64|{y:super(all)})}", &["x"]));
        assert!(cover("{x:{a:int64}}", &["x", "a"]));
        assert!(cover("{x:[int64]}", &["x", "a"]));
        // A path that may hold super(all) or an unknown primitive isn't
        // covered, nor anything above it.
        assert!(!cover("{x:super(all)}", &["x"]));
        assert!(!cover("{x:super(int64|super(all))}", &["x"]));
        assert!(!cover("{x:{y:super(all)}}", &["x"]));
        assert!(!cover("{x:{y:super(all)}}", &["x", "y"]));
        assert!(cover("{x:{y:super(all)},z:int64}", &["z"]));
        assert!(!cover("{x:int64|super(all)}", &["x"]));
        assert!(!cover("{x:date}", &["x"]));
        assert!(!cover("super(all)", &[]));
        assert!(!bounds_cover_all(
            &typ(&sctx, "{x:int64,y:super(all)}"),
            false
        ));
        assert!(bounds_cover_all(&typ(&sctx, "{x:int64,y:bool}"), true));
        assert!(bounds_cover_all(&typ(&sctx, "{x:int64,y:[int64]}"), false));
        assert!(!bounds_cover_all(&typ(&sctx, "{x:int64,y:[int64]}"), true));
    }

    fn path(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn sup(vals: Option<Vec<Value>>) -> Vec<String> {
        vals.unwrap().iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn records() {
        let mut z = ZoneMaps::default();
        assert!(ZoneMaps::default().build().is_none());
        // Bounds at a path are widened, whatever order they come in.
        z.collect(&path(&["b"]), Value::Int64(5), Value::Int64(9));
        z.collect(
            &path(&["a", "y"]),
            Value::String("m".into()),
            Value::String("n".into()),
        );
        z.collect(&path(&["b"]), Value::Int64(-2), Value::Int64(7));
        z.collect(&path(&["a", "x"]), Value::Uint8(1), Value::Uint8(1));
        z.end_frame(0);
        // A frame without a path of an earlier frame, and with a new one.
        z.collect(&path(&["b"]), Value::Int64(100), Value::Int64(200));
        z.collect(&path(&["c"]), Value::Bool(true), Value::Bool(true));
        z.end_frame(1000);
        // A frame with no bounds.
        z.end_frame(3000);
        assert_eq!(
            sup(z.build()),
            [
                "{offset:0::uint64,min:{a:{x:1::uint8::(uint8|missing),y:\"m\"::(string|missing)},b:-2::(int64|missing),c:missing::(bool|missing)},max:{a:{x:1::uint8::(uint8|missing),y:\"n\"::(string|missing)},b:9::(int64|missing),c:missing::(bool|missing)}}",
                "{offset:1000::uint64,min:{a:{x:missing::(uint8|missing),y:missing::(string|missing)},b:100::(int64|missing),c:true::(bool|missing)},max:{a:{x:missing::(uint8|missing),y:missing::(string|missing)},b:200::(int64|missing),c:true::(bool|missing)}}",
                "{offset:3000::uint64,min:{a:{x:missing::(uint8|missing),y:missing::(string|missing)},b:missing::(int64|missing),c:missing::(bool|missing)},max:{a:{x:missing::(uint8|missing),y:missing::(string|missing)},b:missing::(int64|missing),c:missing::(bool|missing)}}",
            ]
        );
    }

    #[test]
    fn columns_and_types() {
        // Bounds of the values themselves replace those of their fields,
        // and bounds of different types are ordered as SuperDB orders
        // them.
        let mut z = ZoneMaps::default();
        z.collect(&path(&["a"]), Value::Int64(1), Value::Int64(2));
        z.collect(&[], Value::String("s".into()), Value::String("t".into()));
        z.collect(&[], Value::Int64(42), Value::Int64(42));
        z.collect(&[], Value::Float64(-1.5), Value::Uint8(7));
        z.end_frame(0);
        assert_eq!(sup(z.build()), ["{offset:0::uint64,min:-1.5,max:\"t\"}"]);
        // A path that's a column in one frame and a record in another is
        // a column, and bounds of different types make a union.
        let mut z = ZoneMaps::default();
        z.collect(&path(&["a", "b"]), Value::Int64(1), Value::Int64(2));
        z.end_frame(0);
        z.collect(
            &path(&["a"]),
            Value::String("x".into()),
            Value::String("y".into()),
        );
        z.end_frame(10);
        z.collect(&path(&["a"]), Value::Int64(3), Value::Int64(4));
        z.end_frame(20);
        assert_eq!(
            sup(z.build()),
            [
                "{offset:0::uint64,min:{a:missing::(int64|string|missing)},max:{a:missing::(int64|string|missing)}}",
                "{offset:10::uint64,min:{a:\"x\"::(int64|string|missing)},max:{a:\"y\"::(int64|string|missing)}}",
                "{offset:20::uint64,min:{a:3::(int64|string|missing)},max:{a:4::(int64|string|missing)}}",
            ]
        );
        // Nothing has bounds.
        let mut z = ZoneMaps::default();
        z.end_frame(0);
        assert_eq!(
            sup(z.build()),
            ["{offset:0::uint64,min:missing,max:missing}"]
        );
    }

    #[test]
    fn order() {
        use Ordering::{Greater, Less};
        let sctx = Context::new();
        let cmp = |a: &Value, b: &Value| compare_values(&sctx, a, b);
        assert_eq!(cmp(&Value::Int8(-1), &Value::Uint64(u64::MAX)), Less);
        assert_eq!(
            cmp(&Value::Uint64(u64::MAX), &Value::Int64(i64::MAX)),
            Greater
        );
        assert_eq!(cmp(&Value::Float64(2.5), &Value::Int64(2)), Greater);
        assert_eq!(
            cmp(&Value::Int64(1_000_000), &Value::String("0".into())),
            Less
        );
        assert_eq!(
            cmp(&Value::String("b".into()), &Value::String("a\u{ff}".into())),
            Greater
        );
        let v4 = Value::Ip("200.0.0.1".parse().unwrap());
        let v6 = Value::Ip("::1".parse().unwrap());
        assert_eq!(cmp(&v4, &v6), Less);
        assert_eq!(cmp(&v4, &Value::Ip("10.0.0.1".parse().unwrap())), Greater);
    }

    #[test]
    fn truncation() {
        let s = |s: &str| Value::String(s.to_string());
        let long = "a".repeat(40);
        assert_eq!(truncate_min(s(&long)), s(&"a".repeat(32)));
        assert_eq!(truncate_max(s(&long)), s(&("a".repeat(31) + "b")));
        assert_eq!(truncate_max(s("short")), s("short"));
        // A character that straddles the limit is cut off whole.
        let wide = "a".repeat(31) + "\u{e9}" + "zzzzzzzz";
        assert_eq!(truncate_min(s(&wide)), s(&"a".repeat(31)));
        assert_eq!(truncate_max(s(&wide)), s(&("a".repeat(30) + "b")));
        // The last character can't be incremented, so the one before is.
        let top = "a".repeat(28) + "\u{10ffff}" + "zzzzzzzz";
        assert_eq!(truncate_max(s(&top)), s(&("a".repeat(27) + "b")));
        let surrogate = "a".repeat(29) + "\u{d7ff}" + "zzzzzzzz";
        assert_eq!(
            truncate_max(s(&surrogate)),
            s(&("a".repeat(29) + "\u{e000}"))
        );
        let b = |b: &[u8]| Value::Bytes(b.to_vec());
        let mut bytes = vec![1u8; 40];
        assert_eq!(truncate_min(b(&bytes)), b(&[1; 32]));
        let mut want = vec![1u8; 32];
        want[31] = 2;
        assert_eq!(truncate_max(b(&bytes)), b(&want));
        bytes[20..].fill(0xff);
        let mut want = vec![1u8; 20];
        want[19] = 2;
        assert_eq!(truncate_max(b(&bytes)), b(&want));
        assert_eq!(truncate_max(b(&[0xff; 40])), b(&[0xff; 40]));
    }
}
