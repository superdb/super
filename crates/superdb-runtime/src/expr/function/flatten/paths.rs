//! The paths, keys and values of a value (Go's `runtime/expr/function`
//! `paths.go`).

use std::collections::HashMap;
use std::sync::Arc;

use superdb::{Field, Type};
use superdb_vector::scode::{self, Builder};
use superdb_vector::stack::grow;
use superdb_vector::types::{TypeView, type_under, view};
use superdb_vector::{
    Any, Array, DynamicValueBuilder, Empty, Error as ErrorVec, StringVec, combine, pick,
    push_view_or_const, type_value_value, under, value_at,
};

use super::{PathValue, Val, build_array, is_container, is_none, untag, walk, wrap_error};
use crate::context::Context;
use crate::expr::function::Function;
use crate::expr::{CATCH_ALL, catch_first};

/// Go's `paths`: the path collection of a value, i.e., the paths of the
/// leaves of the value as produced by flatten.  For a type value, it's the
/// paths of the fields of a record type, descending into the fields that
/// are records.
pub struct Paths {
    rctx: Arc<Context>,
    b: Builder,
    pvs: Vec<PathValue>,
}

impl Paths {
    pub(super) fn new(rctx: &Arc<Context>) -> Paths {
        Paths {
            rctx: rctx.clone(),
            b: Builder::new(),
            pvs: Vec::new(),
        }
    }

    fn paths(&mut self, typ: &Type, bytes: &[u8]) -> Val {
        let sctx = &self.rctx.sctx;
        let (typ, bytes) = untag(typ, bytes);
        if *type_under(&typ) == Type::TYPE {
            let t = match sctx.lookup_by_value(bytes) {
                Ok(t) => t,
                Err(err) => return wrap_error(sctx, &format!("paths: {err}"), &typ, bytes),
            };
            let TypeView::Record(fields) = view(type_under(&t)) else {
                return wrap_error(sctx, "paths: not a record type", &typ, bytes);
            };
            let mut out = Vec::new();
            record_type_paths(fields, &mut Vec::new(), &mut out);
            let paths = out.into_iter().map(|p| path(sctx, p)).collect();
            return build_array(sctx, paths);
        }
        if !is_container(&typ, bytes) {
            // A primitive value is a leaf at the root.
            return build_array(sctx, vec![path(sctx, Vec::new())]);
        }
        self.pvs.clear();
        walk(&mut Vec::new(), &typ, bytes, &mut self.pvs);
        let paths = self.pvs.drain(..).map(|pv| path(sctx, pv.path)).collect();
        build_array(sctx, paths)
    }
}

impl Function for Paths {
    fn call(&mut self, args: &[Any]) -> Any {
        if let Some(vec) = catch_first(&self.rctx.sctx, CATCH_ALL, args, "paths") {
            return vec;
        }
        let vec = &args[0];
        let mut b = std::mem::take(&mut self.b);
        let mut out = DynamicValueBuilder::new();
        for i in 0..vec.len() {
            let (typ, bytes) = value_at(&mut b, vec, i);
            let val = self.paths(&typ, bytes);
            out.write(&val.typ, &val.bytes);
        }
        self.b = b;
        out.build(&self.rctx.sctx)
    }
}

/// Go's `paths.path`: the path value of `elems`.  An empty path is of type
/// `[string]`.
fn path(sctx: &superdb::Context, elems: Vec<Val>) -> Val {
    if elems.is_empty() {
        return Val {
            typ: sctx.lookup_type_array(&Type::STRING),
            bytes: Vec::new(),
        };
    }
    build_array(sctx, elems)
}

/// Go's `recordTypePaths`: appends to `out` the paths of `fields` under
/// `prefix`, descending into the fields whose type is a record type.
fn record_type_paths(fields: &[Field], prefix: &mut Vec<Val>, out: &mut Vec<Vec<Val>>) {
    grow(|| {
        for f in fields {
            prefix.push(Val::string(f.name.as_bytes()));
            match view(type_under(&f.ty)) {
                TypeView::Record(inner) if !inner.is_empty() => {
                    record_type_paths(inner, prefix, out)
                }
                _ => out.push(prefix.clone()),
            }
            prefix.pop();
        }
    })
}

/// Go's `keys`: the field names of a record or a record type value in
/// order and the keys of a map.
pub struct Keys {
    rctx: Arc<Context>,
}

impl Keys {
    pub(super) fn new(rctx: &Arc<Context>) -> Keys {
        Keys { rctx: rctx.clone() }
    }

    /// Go's `recordKeys`: an array of the field names of
    /// `recs[index[i]]` for each i.
    fn record_keys(&self, recs: &[&[Field]], index: &[u32]) -> Any {
        let mut s = StringVec::new_empty(0);
        let mut offsets = vec![0u32];
        for &tag in index {
            let fields = recs[tag as usize];
            for f in fields {
                s.append(&f.name);
            }
            offsets.push(offsets[offsets.len() - 1] + fields.len() as u32);
        }
        let typ = self.rctx.sctx.lookup_type_array(&Type::STRING);
        Array::new(typ, offsets, s.into()).into()
    }
}

impl Function for Keys {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "keys") {
            return vec;
        }
        let vec = under(&args[0]);
        let typ = vec.typ();
        match view(type_under(&typ)) {
            TypeView::Record(fields) => self.record_keys(&[fields], &vec![0; vec.len() as usize]),
            TypeView::Map(key_type, _) => {
                let typ = sctx.lookup_type_array(key_type);
                match push_view_or_const(vec) {
                    Any::Map(m) => Array::new(typ, m.offsets.clone(), m.keys.clone()).into(),
                    // Go panics on an empty view.
                    _ => Empty::new(typ).into(),
                }
            }
            TypeView::Primitive(superdb::Primitive::Type) => {
                let types: Vec<Type> = (0..vec.len())
                    .map(|i| type_under(&type_value_value(vec, i)).clone())
                    .collect();
                let mut recs: Vec<&[Field]> = Vec::new();
                let mut index = Vec::new();
                let mut errs = Vec::new();
                // A type's hash and equality don't change (its interior
                // mutability is its context's).
                #[allow(clippy::mutable_key_type)]
                let mut which: HashMap<Type, u32> = HashMap::new();
                for (i, t) in types.iter().enumerate() {
                    let TypeView::Record(fields) = view(t) else {
                        errs.push(i as u32);
                        continue;
                    };
                    let tag = *which.entry(t.clone()).or_insert_with(|| {
                        recs.push(fields);
                        recs.len() as u32 - 1
                    });
                    index.push(tag);
                }
                let out = self.record_keys(&recs, &index);
                if !errs.is_empty() {
                    let err =
                        ErrorVec::new_wrapped(sctx, "keys: not a record type", &pick(vec, &errs));
                    return combine(&out, &errs, err.into());
                }
                out
            }
            _ => ErrorVec::new_wrapped(sctx, "keys: not a record or map", vec).into(),
        }
    }
}

/// Go's `values`: the field values of a record in order and the values of
/// a map.
pub struct Values {
    rctx: Arc<Context>,
    b: Builder,
}

impl Values {
    pub(super) fn new(rctx: &Arc<Context>) -> Values {
        Values {
            rctx: rctx.clone(),
            b: Builder::new(),
        }
    }
}

impl Function for Values {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "values") {
            return vec;
        }
        let vec = under(&args[0]);
        let typ = vec.typ();
        match view(type_under(&typ)) {
            TypeView::Record(fields) => {
                let mut b = std::mem::take(&mut self.b);
                let mut out = DynamicValueBuilder::new();
                for i in 0..vec.len() {
                    let (_, bytes) = value_at(&mut b, vec, i);
                    let mut vals = Vec::new();
                    let mut it = scode::Iter::new(bytes);
                    for f in fields {
                        let fbytes = it.next_body();
                        if is_none(&f.ty, fbytes) {
                            // An absent optional field has no value.
                            continue;
                        }
                        let (t, b) = untag(&f.ty, fbytes);
                        vals.push(Val::new(&t, b));
                    }
                    if vals.is_empty() {
                        out.write(&sctx.lookup_type_array(&Type::NONE), &[]);
                        continue;
                    }
                    let val = build_array(sctx, vals);
                    out.write(&val.typ, &val.bytes);
                }
                self.b = b;
                out.build(sctx)
            }
            TypeView::Map(_, val_type) => {
                let typ = sctx.lookup_type_array(val_type);
                match push_view_or_const(vec) {
                    Any::Map(m) => Array::new(typ, m.offsets.clone(), m.values.clone()).into(),
                    // Go panics on an empty view.
                    _ => Empty::new(typ).into(),
                }
            }
            _ => ErrorVec::new_wrapped(sctx, "values: not a record or map", vec).into(),
        }
    }
}
