//! Functions that take values apart into paths and put them back together
//! (Go's `runtime/expr/function` `flatten.go`, plus `paths.go` in
//! [`paths`] and `nestdotted.go` in [`nestdotted`]).
//!
//! A path is an array whose elements navigate into a value: a string
//! selects a record field, an integer selects an array (or set) element,
//! and any other value selects a map entry by key.  A path-value collection
//! is an array of `{path,value}` records, each giving the path to a leaf of
//! a value and the leaf value.  A leaf is a value that isn't a record,
//! array, set, or map, or is an empty record, array, set, or map.  flatten
//! turns a value into its path-value collection and unflatten turns a
//! path-value collection back into a value.
//!
//! Go works on `super.Value`s here, one value at a time; this module does
//! the same on [`Val`]s, a type and a body.  Walking a value and building
//! one recurse on a grown stack, so deeply nested values don't overflow it.

pub mod nestdotted;
pub mod paths;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use superdb::{Field, Primitive, Type};
use superdb_vector::scode::{self, Builder};
use superdb_vector::stack::grow;
use superdb_vector::types::{TypeView, decode_value, type_under, view};
use superdb_vector::{Any, DynamicValueBuilder, value_at};

use super::{Function, Spec};
use crate::context::Context;

/// The function `name` if it's one of this module's.
pub(super) fn lookup(rctx: &Arc<Context>, name: &str) -> Option<Spec> {
    Some(match name {
        "flatten" => Spec::unary(Flatten::new(rctx)),
        "keys" => Spec::unary(paths::Keys::new(rctx)),
        "nest_dotted" => Spec::unary(nestdotted::NestDotted::new(rctx)),
        "paths" => Spec::unary(paths::Paths::new(rctx)),
        "unflatten" => Spec::unary(Unflatten::new(rctx)),
        "values" => Spec::unary(paths::Values::new(rctx)),
        _ => return None,
    })
}

/// Go's `maxUnflattenArrayLen`: the limit on the length of an array created
/// by unflatten (e.g., from a path with a large index).
const MAX_UNFLATTEN_ARRAY_LEN: i64 = 1 << 20;

/// A value: its type and its body (Go's `super.Value`).
#[derive(Clone, Debug)]
pub struct Val {
    /// The type.
    pub typ: Type,
    /// The body.
    pub bytes: Vec<u8>,
}

impl Val {
    /// A value of type `typ` with body `bytes`.
    pub fn new(typ: &Type, bytes: &[u8]) -> Val {
        Val {
            typ: typ.clone(),
            bytes: bytes.to_vec(),
        }
    }

    /// Go's `super.NewString`.
    pub fn string(s: &[u8]) -> Val {
        Val::new(&Type::STRING, s)
    }

    /// Go's `super.NewInt64`.
    pub fn int64(v: i64) -> Val {
        Val::new(&Type::INT64, &scode::encode_int(v))
    }
}

/// Go's `sup.FormatValue` of the value of type `typ` with body `bytes`.
pub(crate) fn format_value(typ: &Type, bytes: &[u8]) -> String {
    match decode_value(typ, bytes) {
        Ok(v) => superdb::sup::format_value(&v),
        Err(err) => format!("<{err}>"),
    }
}

/// Go's `super.Context.WrapError`: the error `{message:msg,on:val}`.
pub(crate) fn wrap_error(sctx: &superdb::Context, msg: &str, typ: &Type, bytes: &[u8]) -> Val {
    let rec = sctx.must_lookup_type_record(vec![
        Field::new("message", Type::STRING),
        Field::new("on", typ.clone()),
    ]);
    let mut b = Vec::new();
    scode::append(&mut b, msg.as_bytes());
    scode::append(&mut b, bytes);
    Val {
        typ: sctx.lookup_type_error(&rec),
        bytes: b,
    }
}

/// A leaf of a value and its path (Go's `pathValue`).
struct PathValue {
    path: Vec<Val>,
    val: Val,
}

/// Go's `flatten`: the path-value collection of a value.
pub struct Flatten {
    rctx: Arc<Context>,
    b: Builder,
    pvs: Vec<PathValue>,
}

impl Flatten {
    fn new(rctx: &Arc<Context>) -> Flatten {
        Flatten {
            rctx: rctx.clone(),
            b: Builder::new(),
            pvs: Vec::new(),
        }
    }

    /// The path-value collection for the value or the value itself if it
    /// isn't a record, array, set, or map.
    fn flatten(&mut self, typ: &Type, bytes: &[u8]) -> Val {
        let sctx = &self.rctx.sctx;
        let (ut, ub) = untag(typ, bytes);
        if !is_container(&ut, ub) {
            return Val::new(typ, bytes);
        }
        self.pvs.clear();
        walk(&mut Vec::new(), typ, bytes, &mut self.pvs);
        let mut vals = Vec::with_capacity(self.pvs.len());
        for pv in self.pvs.drain(..) {
            let path = if pv.path.is_empty() {
                Val {
                    typ: sctx.lookup_type_array(&Type::STRING),
                    bytes: Vec::new(),
                }
            } else {
                build_array(sctx, pv.path)
            };
            let rec = sctx.must_lookup_type_record(vec![
                Field::new("path", path.typ.clone()),
                Field::new("value", pv.val.typ.clone()),
            ]);
            let mut b = Vec::new();
            scode::append(&mut b, &path.bytes);
            scode::append(&mut b, &pv.val.bytes);
            vals.push(Val { typ: rec, bytes: b });
        }
        build_array(sctx, vals)
    }
}

impl Function for Flatten {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = &args[0];
        let mut b = std::mem::take(&mut self.b);
        let mut out = DynamicValueBuilder::new();
        for i in 0..vec.len() {
            let (typ, bytes) = value_at(&mut b, vec, i);
            let val = self.flatten(&typ, bytes);
            out.write(&val.typ, &val.bytes);
        }
        self.b = b;
        out.build(&self.rctx.sctx)
    }
}

/// Go's `flatten.walk`: appends the leaves of the value under `path` to
/// `pvs`.
fn walk(path: &mut Vec<Val>, typ: &Type, bytes: &[u8], pvs: &mut Vec<PathValue>) {
    grow(|| {
        let (ut, ub) = untag(typ, bytes);
        if !is_container(&ut, ub) {
            // A leaf keeps its union or option type, e.g., so that an
            // optional field is optional after unflatten.
            leaf(pvs, path, typ, bytes);
            return;
        }
        let (typ, bytes) = (ut, ub);
        let n = pvs.len();
        match view(type_under(&typ)) {
            TypeView::Record(fields) => {
                let mut it = scode::Iter::new(bytes);
                for f in fields {
                    let fbytes = it.next_body();
                    if is_none(&f.ty, fbytes) {
                        // An absent optional field has no leaf.
                        continue;
                    }
                    path.push(Val::string(f.name.as_bytes()));
                    walk(path, &f.ty, fbytes, pvs);
                    path.pop();
                }
            }
            TypeView::Array(inner) | TypeView::Set(inner) => {
                let mut it = scode::Iter::new(bytes);
                let mut k = 0i64;
                while !it.done() {
                    // The union type of the elements of an array with mixed
                    // types isn't part of the type of the element, unlike a
                    // union type of a record field, so it's dropped.
                    let (et, eb) = untag_union(inner, it.next_body());
                    path.push(Val::int64(k));
                    walk(path, &et, eb, pvs);
                    path.pop();
                    k += 1;
                }
            }
            TypeView::Map(kt, vt) => {
                let mut it = scode::Iter::new(bytes);
                while !it.done() {
                    let (kt, kb) = untag(kt, it.next_body());
                    let (vt, vb) = untag_union(vt, it.next_body());
                    path.push(Val::new(&kt, kb));
                    walk(path, &vt, vb, pvs);
                    path.pop();
                }
            }
            _ => {}
        }
        if pvs.len() == n {
            // An empty container is a leaf.
            leaf(pvs, path, &typ, bytes);
        }
    })
}

fn leaf(pvs: &mut Vec<PathValue>, path: &[Val], typ: &Type, bytes: &[u8]) {
    pvs.push(PathValue {
        path: path.to_vec(),
        val: Val::new(typ, bytes),
    });
}

/// Go's `untag`: the value without any union types (and options), i.e.,
/// the underlying value of a union or some value.  A none value is
/// returned as is.
pub(crate) fn untag<'a>(typ: &Type, mut bytes: &'a [u8]) -> (Type, &'a [u8]) {
    let mut typ = typ.clone();
    loop {
        let next = match view(type_under(&typ)) {
            TypeView::Union(types) => {
                let (tag, b) = scode::untag(bytes);
                bytes = b;
                types[tag].clone()
            }
            TypeView::Option(inner) => match scode::decode_option(bytes) {
                None => return (typ, bytes),
                Some(b) => {
                    bytes = b;
                    inner.clone()
                }
            },
            _ => return (typ, bytes),
        };
        typ = next;
    }
}

/// Go's `untagUnion`: the value without any union types.
fn untag_union<'a>(typ: &Type, mut bytes: &'a [u8]) -> (Type, &'a [u8]) {
    let mut typ = typ.clone();
    while let TypeView::Union(types) = view(type_under(&typ)) {
        let (tag, b) = scode::untag(bytes);
        bytes = b;
        typ = types[tag].clone();
    }
    (typ, bytes)
}

/// Go's `isContainer`.  (Go also checks for a null body, which values no
/// longer have.)
pub(crate) fn is_container(typ: &Type, _bytes: &[u8]) -> bool {
    matches!(
        view(type_under(typ)),
        TypeView::Record(_) | TypeView::Array(_) | TypeView::Set(_) | TypeView::Map(..)
    )
}

/// Go's `super.IsNone`: whether the value is an option's none.
pub(crate) fn is_none(typ: &Type, bytes: &[u8]) -> bool {
    matches!(view(type_under(typ)), TypeView::Option(_)) && scode::decode_option(bytes).is_none()
}

fn is_union(typ: &Type) -> bool {
    matches!(view(type_under(typ)), TypeView::Union(_))
}

/// Go's `buildArray`: an array of `vals`, whose element type is the type of
/// the vals or the union of their types.  The vals must not have union
/// types.
pub(crate) fn build_array(sctx: &superdb::Context, mut vals: Vec<Val>) -> Val {
    let inner = type_of(sctx, &mut vals);
    let mut b = Vec::new();
    for val in &vals {
        append_as(&mut b, &inner, val);
    }
    Val {
        typ: sctx.lookup_type_array(&inner),
        bytes: b,
    }
}

/// Go's `typeOf`: the type of `vals` or the union of their types.  An empty
/// vals has type null.  If vals have different types and any has a union
/// type, then the vals with union types are replaced by their untagged
/// values since a union can't contain a union.
fn type_of(sctx: &superdb::Context, vals: &mut [Val]) -> Type {
    let mut types = unique_types(vals);
    if types.len() > 1 && types.iter().any(is_union) {
        for val in vals.iter_mut() {
            if is_union(&val.typ) {
                let (t, b) = untag_union(&val.typ, &val.bytes);
                *val = Val::new(&t, b);
            }
        }
        types = unique_types(vals);
    }
    match types.len() {
        0 => Type::NULL,
        1 => types.pop().expect("one type"),
        _ => sctx.must_lookup_type_union(&types),
    }
}

fn unique_types(vals: &[Val]) -> Vec<Type> {
    superdb::unique_types(vals.iter().map(|v| v.typ.clone()).collect())
}

/// Go's `appendAs`: appends `val` to `b` as a value of `typ`, which is
/// either the type of `val` or a union containing it.
fn append_as(b: &mut Vec<u8>, typ: &Type, val: &Val) {
    scode::append(b, &body_as(typ, val));
}

/// Go's `bodyAs`: the body of `val` as a value of `typ`, which is either the
/// type of `val` or a union containing it.
fn body_as<'a>(typ: &Type, val: &'a Val) -> Cow<'a, [u8]> {
    if matches!(typ, Type::Union(_))
        && val.typ != *typ
        && let Some(tag) = typ.union_tag(&val.typ)
    {
        let mut b = Vec::new();
        scode::append(&mut b, &scode::encode_uint(tag as u64));
        scode::append(&mut b, &val.bytes);
        return Cow::Owned(b);
    }
    Cow::Borrowed(&val.bytes)
}

/// Go's `unflatten`: the value described by a path-value collection.
pub struct Unflatten {
    rctx: Arc<Context>,
    b: Builder,
}

impl Unflatten {
    fn new(rctx: &Arc<Context>) -> Unflatten {
        Unflatten {
            rctx: rctx.clone(),
            b: Builder::new(),
        }
    }

    /// The value described by the path-value collection or the value
    /// itself if it isn't an array or set.
    fn unflatten(&self, in_typ: &Type, in_bytes: &[u8]) -> Result<Val, String> {
        let sctx = &self.rctx.sctx;
        let (typ, bytes) = untag(in_typ, in_bytes);
        let inner = match view(type_under(&typ)) {
            TypeView::Array(inner) | TypeView::Set(inner) => inner,
            _ => return Ok(Val::new(in_typ, in_bytes)),
        };
        let mut root = Node::default();
        let mut it = scode::Iter::new(bytes);
        while !it.done() {
            let (et, eb) = untag(inner, it.next_body());
            let (path, leaf) = parse_path_value(&et, eb)?;
            root.set(&path, leaf)?;
        }
        if root.kind == NodeKind::Empty {
            return Ok(Val {
                typ: sctx.must_lookup_type_record(Vec::new()),
                bytes: Vec::new(),
            });
        }
        root.build(sctx)
    }
}

impl Function for Unflatten {
    fn call(&mut self, args: &[Any]) -> Any {
        let vec = &args[0];
        let sctx = &self.rctx.sctx;
        let mut b = std::mem::take(&mut self.b);
        let mut out = DynamicValueBuilder::new();
        for i in 0..vec.len() {
            let (typ, bytes) = value_at(&mut b, vec, i);
            let result = self
                .unflatten(&typ, bytes)
                .unwrap_or_else(|err| wrap_error(sctx, &format!("unflatten: {err}"), &typ, bytes));
            out.write(&result.typ, &result.bytes);
        }
        self.b = b;
        out.build(sctx)
    }
}

/// Go's `parsePathValue`: the path and value of a `{path,value}` record.
fn parse_path_value(typ: &Type, bytes: &[u8]) -> Result<(Vec<Val>, Val), String> {
    let TypeView::Record(fields) = view(type_under(typ)) else {
        return Err(format!(
            "element is not a {{path,value}} record: {}",
            format_value(typ, bytes)
        ));
    };
    let (Some(path), Some(leaf)) = (deref(fields, bytes, "path"), deref(fields, bytes, "value"))
    else {
        return Err(format!(
            "element is not a {{path,value}} record: {}",
            type_under(typ)
        ));
    };
    let path = parse_path(&path.0, path.1)?;
    Ok((path, Val::new(&leaf.0, leaf.1)))
}

/// Go's `Value.Deref`: the field `name` of a record with `fields` and body
/// `bytes`.
fn deref<'a>(fields: &[Field], bytes: &'a [u8], name: &str) -> Option<(Type, &'a [u8])> {
    let col = fields.iter().position(|f| f.name == name)?;
    let mut it = scode::Iter::new(bytes);
    let mut b: &[u8] = &[];
    for _ in 0..=col {
        if it.done() {
            return None;
        }
        b = it.next_body();
    }
    Some((fields[col].ty.clone(), b))
}

/// Go's `ParsePath`: the elements of a path, which is either an array (or
/// set) of path elements or a string abbreviation of a path, e.g., "x.1.y"
/// for `["x",1,"y"]`, where an element of the abbreviation that is an
/// unsigned decimal number is an integer.  An abbreviation can't express a
/// field name containing a period.
pub fn parse_path(typ: &Type, bytes: &[u8]) -> Result<Vec<Val>, String> {
    let (typ, bytes) = untag(typ, bytes);
    match view(type_under(&typ)) {
        TypeView::Primitive(Primitive::String) => Ok(parse_path_string(bytes)),
        TypeView::Array(inner) | TypeView::Set(inner) => {
            let mut elems = Vec::new();
            let mut it = scode::Iter::new(bytes);
            while !it.done() {
                let (t, b) = untag(inner, it.next_body());
                elems.push(Val::new(&t, b));
            }
            Ok(elems)
        }
        _ => Err(format!(
            "path must be an array or string: {}",
            format_value(&typ, bytes)
        )),
    }
}

/// Go's `ParsePaths`: the paths of a path collection, which is either an
/// array (or set) of paths, each of which is an array (not a string
/// abbreviation), or a string abbreviation of a collection, e.g.,
/// "x.1.y,a.b" for `[["x",1,"y"],["a","b"]]`.  An abbreviation can't
/// express a field name containing a period or comma.
pub fn parse_paths(typ: &Type, bytes: &[u8]) -> Result<Vec<Vec<Val>>, String> {
    let (typ, bytes) = untag(typ, bytes);
    match view(type_under(&typ)) {
        TypeView::Primitive(Primitive::String) => {
            Ok(bytes.split(|&c| c == b',').map(parse_path_string).collect())
        }
        TypeView::Array(inner) | TypeView::Set(inner) => {
            let mut out = Vec::new();
            let mut it = scode::Iter::new(bytes);
            while !it.done() {
                let (t, b) = untag(inner, it.next_body());
                if !matches!(view(type_under(&t)), TypeView::Array(_) | TypeView::Set(_)) {
                    return Err(format!(
                        "path in a path collection must be an array: {}",
                        format_value(&t, b)
                    ));
                }
                out.push(parse_path(&t, b)?);
            }
            Ok(out)
        }
        _ => Err(format!(
            "path collection must be an array or string: {}",
            format_value(&typ, bytes)
        )),
    }
}

fn parse_path_string(s: &[u8]) -> Vec<Val> {
    s.split(|&c| c == b'.')
        .map(|elem| {
            if !elem.is_empty()
                && elem.iter().all(u8::is_ascii_digit)
                && let Some(k) = std::str::from_utf8(elem)
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
            {
                return Val::int64(k);
            }
            Val::string(elem)
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum NodeKind {
    #[default]
    Empty,
    Leaf,
    Record,
    Array,
    Map,
}

/// Go's `node`: a value under construction by unflatten.
#[derive(Default)]
struct Node {
    kind: NodeKind,
    leaf: Option<Val>,
    /// The field names (as string values), array indexes (as int64
    /// values), or map keys of the children in the order of their first
    /// appearance.
    keys: Vec<Val>,
    children: Vec<Node>,
    index: HashMap<(Type, Vec<u8>), usize>,
}

impl Drop for Node {
    /// Drops a deeply nested node without overflowing the stack.
    fn drop(&mut self) {
        if !self.children.is_empty() {
            let children = std::mem::take(&mut self.children);
            grow(|| drop(children));
        }
    }
}

/// Go's `kindOfElem`.
fn kind_of_elem(elem: &Val) -> NodeKind {
    match type_under(&elem.typ).primitive() {
        Some(Primitive::String) => NodeKind::Record,
        Some(p) if p.id() <= Primitive::Int128.id() => NodeKind::Array,
        _ => NodeKind::Map,
    }
}

fn kind_name(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Record => "record field",
        NodeKind::Array => "array index",
        _ => "map key",
    }
}

impl Node {
    fn with_kind(kind: NodeKind, leaf: Option<Val>) -> Node {
        Node {
            kind,
            leaf,
            keys: Vec::new(),
            children: Vec::new(),
            index: HashMap::new(),
        }
    }

    /// Go's `node.set`: sets the value at `path`, replacing any value
    /// already there.  (Go recurses; this loops.)
    fn set(&mut self, path: &[Val], leaf: Val) -> Result<(), String> {
        let mut n = self;
        for elem in path {
            let kind = kind_of_elem(elem);
            if n.kind == NodeKind::Empty || n.kind == NodeKind::Leaf {
                *n = Node::with_kind(kind, None);
            } else if n.kind != kind {
                return Err(format!(
                    "path element {} conflicts with {} of earlier path",
                    format_value(&elem.typ, &elem.bytes),
                    kind_name(n.kind)
                ));
            }
            let key = n.key(elem)?;
            let id = (key.typ.clone(), key.bytes.clone());
            let k = match n.index.get(&id) {
                Some(&k) => k,
                None => {
                    let k = n.children.len();
                    n.index.insert(id, k);
                    n.keys.push(key);
                    n.children.push(Node::default());
                    k
                }
            };
            n = &mut n.children[k];
        }
        *n = Node::with_kind(NodeKind::Leaf, Some(leaf));
        Ok(())
    }

    /// Go's `node.key`: `elem` as a field name, array index (as an int64),
    /// or map key.
    fn key(&self, elem: &Val) -> Result<Val, String> {
        match self.kind {
            NodeKind::Record => Ok(Val::string(&elem.bytes)),
            NodeKind::Array => {
                let id = type_under(&elem.typ).primitive().map_or(0, Primitive::id);
                let k = if id >= Primitive::Int8.id() {
                    scode::decode_int(&elem.bytes)
                } else {
                    let u = scode::decode_uint(&elem.bytes);
                    if u >= MAX_UNFLATTEN_ARRAY_LEN as u64 {
                        MAX_UNFLATTEN_ARRAY_LEN
                    } else {
                        u as i64
                    }
                };
                if k < 0 {
                    return Err(format!("negative array index {k}"));
                }
                if k >= MAX_UNFLATTEN_ARRAY_LEN {
                    return Err(format!(
                        "array index {} exceeds limit of {}",
                        format_value(&elem.typ, &elem.bytes),
                        MAX_UNFLATTEN_ARRAY_LEN - 1
                    ));
                }
                Ok(Val::int64(k))
            }
            _ => Ok(elem.clone()),
        }
    }

    /// Go's `node.build`.
    fn build(&self, sctx: &superdb::Context) -> Result<Val, String> {
        grow(|| match self.kind {
            NodeKind::Leaf => Ok(self.leaf.clone().expect("leaf")),
            NodeKind::Record => {
                let mut fields = Vec::with_capacity(self.children.len());
                let mut b = Vec::new();
                for (key, child) in self.keys.iter().zip(&self.children) {
                    let val = child.build(sctx)?;
                    let name = String::from_utf8_lossy(&key.bytes).into_owned();
                    fields.push(Field::new(name, val.typ));
                    scode::append(&mut b, &val.bytes);
                }
                let typ = sctx
                    .lookup_type_record(fields)
                    .map_err(|err| err.to_string())?;
                Ok(Val { typ, bytes: b })
            }
            NodeKind::Array => self.build_array(sctx),
            NodeKind::Map => {
                let mut keys = self.keys.clone();
                let mut vals = Vec::with_capacity(self.children.len());
                for child in &self.children {
                    vals.push(child.build(sctx)?);
                }
                let key_type = type_of(sctx, &mut keys);
                let val_type = type_of(sctx, &mut vals);
                let mut b = Vec::new();
                for (key, val) in keys.iter().zip(&vals) {
                    append_as(&mut b, &key_type, key);
                    append_as(&mut b, &val_type, val);
                }
                Ok(Val {
                    typ: sctx.lookup_type_map(&key_type, &val_type),
                    bytes: scode::normalize_map(&b),
                })
            }
            NodeKind::Empty => Err("empty path".to_string()),
        })
    }

    /// Go's `node.buildArray`: an array whose elements are the children at
    /// their indexes.  If there are missing indexes, the elements are
    /// options and the missing elements are none.
    fn build_array(&self, sctx: &superdb::Context) -> Result<Val, String> {
        let length = self
            .keys
            .iter()
            .map(|key| scode::decode_int(&key.bytes) + 1)
            .max()
            .unwrap_or(0);
        // slots maps an index to its position in vals or None if it's
        // missing.
        let mut slots: Vec<Option<usize>> = vec![None; length as usize];
        let mut vals = Vec::with_capacity(self.children.len());
        for (key, child) in self.keys.iter().zip(&self.children) {
            let val = child.build(sctx)?;
            slots[scode::decode_int(&key.bytes) as usize] = Some(vals.len());
            vals.push(val);
        }
        let inner = type_of(sctx, &mut vals);
        let mut b = Vec::new();
        if vals.len() as i64 == length {
            for slot in slots.into_iter().flatten() {
                append_as(&mut b, &inner, &vals[slot]);
            }
            return Ok(Val {
                typ: sctx.lookup_type_array(&inner),
                bytes: b,
            });
        }
        // Go panics if the elements are options (or none) since there's
        // no option of an option.  Here such elements are the array's
        // elements as they are, and a missing element is a none of their
        // type.
        let nested = matches!(view(type_under(&inner)), TypeView::Option(_)) || inner == Type::NONE;
        let elem_type = if nested {
            inner.clone()
        } else {
            sctx.try_lookup_type_option(&inner)
                .map_err(|err| err.to_string())?
        };
        for slot in slots {
            let mut o = Vec::new();
            match slot {
                None if inner == Type::NONE => {}
                None => {
                    scode::append(
                        &mut o,
                        &scode::encode_uint(u64::from(superdb_vector::types::OPTION_NONE_TAG)),
                    );
                }
                Some(slot) if nested => o.extend_from_slice(&body_as(&inner, &vals[slot])),
                Some(slot) => {
                    scode::append(
                        &mut o,
                        &scode::encode_uint(u64::from(superdb_vector::types::OPTION_SOME_TAG)),
                    );
                    scode::append(&mut o, &body_as(&inner, &vals[slot]));
                }
            }
            scode::append(&mut b, &o);
        }
        Ok(Val {
            typ: sctx.lookup_type_array(&elem_type),
            bytes: b,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use superdb_vector::{Any, Const, Dict, Named, TypeValue, View, from_values, to_values};

    use super::*;
    use crate::expr::call::Call;
    use crate::expr::{Evaluator, This};

    fn rctx() -> Arc<Context> {
        Context::new(superdb::Context::new())
    }

    fn vec_of(rctx: &Arc<Context>, vals: &[&str]) -> Any {
        let vals: Vec<superdb::Value> = vals
            .iter()
            .map(|s| superdb::sup::parse_value(&rctx.sctx, s).unwrap())
            .collect();
        from_values(&rctx.sctx, &vals).unwrap()
    }

    fn call(rctx: &Arc<Context>, name: &str, input: &Any) -> Vec<String> {
        let f = super::super::new(rctx, name, 1).unwrap_or_else(|_| panic!("{name}"));
        let out = Call::new(rctx, f, vec![Box::new(This)]).eval(input);
        assert_eq!(out.len(), input.len());
        to_values(&out)
            .unwrap()
            .iter()
            .map(superdb::sup::format_value)
            .collect()
    }

    fn check(name: &str, input: &[&str], want: &[&str]) {
        let rctx = rctx();
        assert_eq!(call(&rctx, name, &vec_of(&rctx, input)), want, "{name}");
    }

    #[test]
    fn flatten_values() {
        check(
            "flatten",
            &[
                "{a:1,b:{c:[1,\"x\"]}}",
                "1",
                "{}",
                "{a?:none::int64,b:some(1)}",
                "error(\"e\")",
            ],
            &[
                "[{path:[\"a\"],value:1},{path:[\"b\",\"c\",0],value:1},{path:[\"b\",\"c\",1],value:\"x\"}]",
                "1",
                "[{path:[]::[string],value:{}}]",
                "[{path:[\"b\"],value?:1}]",
                "error(\"e\")",
            ],
        );
    }

    #[test]
    fn unflatten_errors() {
        check(
            "unflatten",
            &[
                "[{path:1,value:1}]",
                "[{path:[\"a\",0],value:1},{path:[\"a\",\"b\"],value:2}]",
                "[{path:[-1],value:1}]",
                "[{path:[1048576::uint64],value:1}]",
                "[]",
                "null",
            ],
            &[
                "error({message:\"unflatten: path must be an array or string: 1\",on:[{path:1,value:1}]})",
                "error({message:\"unflatten: path element \\\"b\\\" conflicts with array index of earlier path\",on:[{path:[\"a\",0],value:1},{path:[\"a\",\"b\"],value:2}]})",
                "error({message:\"unflatten: negative array index -1\",on:[{path:[-1],value:1}]})",
                "error({message:\"unflatten: array index 1048576::uint64 exceeds limit of 1048575\",on:[{path:[1048576::uint64],value:1}]})",
                "{}",
                "null",
            ],
        );
    }

    /// Go panics on an array with missing elements whose elements are
    /// options, since there's no option of an option.
    #[test]
    fn unflatten_missing_option_elements() {
        check(
            "unflatten",
            &[
                "[{path:[1],value:some(1)}]",
                "[{path:[2],value:none::int64},{path:[0],value:some(1)}]",
                "[{path:[1],value:1},{path:[3],value:some(2)}]",
            ],
            &[
                "[none::int64,some(1)]",
                "[some(1),none::int64,none::int64]",
                "[none::option(int64|option(int64)),some(1::(int64|option(int64))),none::option(int64|option(int64)),some(some(2)::(int64|option(int64)))]",
            ],
        );
    }

    #[test]
    fn keys_values_paths() {
        let input = &["{a:1,b:{c:2}}", "map{\"x\":1}", "1", "null", "error(\"e\")"];
        check(
            "keys",
            input,
            &[
                "[\"a\",\"b\"]",
                "[\"x\"]",
                "error({message:\"keys: not a record or map\",on:1})",
                "null",
                "error({message:\"keys: error value encountered\",on:error(\"e\")})",
            ],
        );
        check(
            "values",
            input,
            &[
                "[1,{c:2}]",
                "[1]",
                "error({message:\"values: not a record or map\",on:1})",
                "null",
                "error({message:\"values: error value encountered\",on:error(\"e\")})",
            ],
        );
        check(
            "paths",
            input,
            &[
                "[[\"a\"],[\"b\",\"c\"]]",
                "[[\"x\"]]",
                "[[]::[string]]",
                "null",
                "error({message:\"paths: error value encountered\",on:error(\"e\")})",
            ],
        );
    }

    #[test]
    fn keys_of_type_values() {
        let rctx = rctx();
        let sctx = &rctx.sctx;
        let rec = |s: &str| superdb::sup::parse_type(sctx, s).unwrap();
        let types = [
            rec("{a:int64}"),
            Type::INT64,
            rec("{b:string,c:{d:int64}}"),
            rec("{a:int64}"),
        ];
        let input: Any = TypeValue::new(sctx, &types).into();
        assert_eq!(
            call(&rctx, "keys", &input),
            [
                "[\"a\"]",
                "error({message:\"keys: not a record type\",on:<int64>})",
                "[\"b\",\"c\"]",
                "[\"a\"]",
            ]
        );
        assert_eq!(
            call(&rctx, "paths", &input),
            [
                "[[\"a\"]]",
                "error({message:\"paths: not a record type\",on:<int64>})",
                "[[\"b\"],[\"c\",\"d\"]]",
                "[[\"a\"]]",
            ]
        );
    }

    /// Const, View, Dict and Named inputs.
    #[test]
    fn vector_forms() {
        let rctx = rctx();
        let sctx = &rctx.sctx;
        let parse = |s: &str| superdb::sup::parse_value(sctx, s).unwrap();
        let map: Any = Const::from_super_value(sctx, &parse("map{\"x\":1,\"y\":2}"), 2).into();
        assert_eq!(
            call(&rctx, "keys", &map),
            ["[\"x\",\"y\"]", "[\"x\",\"y\"]"]
        );
        assert_eq!(call(&rctx, "values", &map), ["[1,2]", "[1,2]"]);
        let dotted: Any = Const::from_super_value(sctx, &parse("{\"a.b\":1,c:2}"), 2).into();
        assert_eq!(
            call(&rctx, "nest_dotted", &dotted),
            ["{a:{b:1},c:2}", "{a:{b:1},c:2}"]
        );
        let recs = vec_of(&rctx, &["{\"a.b\":1}", "{\"a.b\":2}", "{\"a.b\":3}"]);
        let view: Any = View::new(recs, vec![2, 0]).into();
        assert_eq!(
            call(&rctx, "nest_dotted", &view),
            ["{a:{b:3}}", "{a:{b:1}}"]
        );
        assert_eq!(
            call(&rctx, "flatten", &view),
            ["[{path:[\"a.b\"],value:3}]", "[{path:[\"a.b\"],value:1}]"]
        );
        let maps = vec_of(&rctx, &["map{\"x\":1}", "map{\"y\":2,\"z\":3}"]);
        let view: Any = View::new(maps, vec![1]).into();
        assert_eq!(call(&rctx, "keys", &view), ["[\"y\",\"z\"]"]);
        let dict: Any = Dict::new(vec_of(&rctx, &["1", "2"]), vec![1, 0, 1], vec![1, 2]).into();
        assert_eq!(call(&rctx, "flatten", &dict), ["2", "1", "2"]);
        assert_eq!(call(&rctx, "paths", &dict), ["[[]::[string]]"; 3]);
        let rec = vec_of(&rctx, &["{b:1,a:{c:2}}"]);
        let foo = sctx.lookup_type_named("foo", &rec.typ()).unwrap();
        let named: Any = Named::new(foo, rec).into();
        assert_eq!(call(&rctx, "keys", &named), ["[\"b\",\"a\"]"]);
        assert_eq!(call(&rctx, "values", &named), ["[1,{c:2}]"]);
        assert_eq!(call(&rctx, "nest_dotted", &named), ["{b:1,a:{c:2}}::foo"]);
        assert_eq!(
            call(&rctx, "flatten", &named),
            ["[{path:[\"b\"],value:1},{path:[\"a\",\"c\"],value:2}]"]
        );
    }

    #[test]
    fn nest_dotted_errors() {
        check(
            "nest_dotted",
            &["{a:1,\"a.b\":2}", "\"x\"", "null"],
            &[
                "error({message:\"nest_dotted: duplicate field: \\\"a\\\"\",on:{a:1,\"a.b\":2}})",
                "error({message:\"nest_dotted: non-record value\",on:\"x\"})",
                "null",
            ],
        );
    }

    #[test]
    fn path_abbreviations() {
        let p = |s: &str| {
            parse_path_string(s.as_bytes())
                .iter()
                .map(|v| format_value(&v.typ, &v.bytes))
                .collect::<Vec<_>>()
                .join(",")
        };
        assert_eq!(p("a.1.b"), "\"a\",1,\"b\"");
        assert_eq!(p(""), "\"\"");
        assert_eq!(p("-1.01.+1"), "\"-1\",1,\"+1\"");
        assert_eq!(p("99999999999999999999"), "\"99999999999999999999\"");
        let paths = parse_paths(&Type::STRING, b"a.0,b").unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[1].len(), 1);
    }

    /// Deeply nested values are flattened, unflattened and dropped on a
    /// small stack.
    #[test]
    fn deep_values() {
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let rctx = rctx();
                let n = 20_000;
                let path = vec!["a"; n].join(".");
                let input = vec_of(
                    &rctx,
                    &[
                        &format!("[{{path:\"{path}\",value:1}}]"),
                        &format!("[{{path:[{}],value:1}}]", vec!["0"; n].join(",")),
                    ],
                );
                let mut unflatten = Call::new(
                    &rctx,
                    super::super::new(&rctx, "unflatten", 1).unwrap(),
                    vec![Box::new(This)],
                );
                let deep = unflatten.eval(&input);
                for name in ["flatten", "paths"] {
                    let mut f = Call::new(
                        &rctx,
                        super::super::new(&rctx, name, 1).unwrap(),
                        vec![Box::new(This)],
                    );
                    let out = f.eval(&deep);
                    for v in to_values(&out).unwrap() {
                        let s = superdb::sup::format_value(&v);
                        assert!(s.len() > 2 * n, "{name}: {}", s.len());
                    }
                }
                // A conflict deep in a path drops a deep tree of nodes.
                let conflict = vec_of(
                    &rctx,
                    &[&format!(
                        "[{{path:\"{path}\",value:1}},{{path:\"{path}.0\",value:1}},{{path:\"{path}.x\",value:1}}]"
                    )],
                );
                let out = unflatten.eval(&conflict);
                assert_eq!(out.kind(), superdb_vector::Kind::Error);
                drop(deep);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
