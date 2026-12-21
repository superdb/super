//! Record expressions (Go's `runtime/expr/recordexpr.go`), including the
//! put operator's (`NewPutRecordExpr`).
//!
//! A record expression builds a record from its elements in order: a field
//! adds a field or replaces the value of an earlier one (keeping its
//! place), and a spread adds or replaces the fields of a record (or the
//! keys of a map with string keys).  A field whose value is a plain none
//! is deleted.

use std::collections::HashMap;
use std::sync::Arc;

use superdb::Field;
use superdb_vector::types::{Type, TypeView, record_fields, view};
use superdb_vector::{
    APPLY_NONE, Any, Error as ErrorVec, Map, Record, pick, push_view_or_const, under,
};

use super::dot::{DotEntity, DotExpr};
use super::mapspread::{map_to_records, put_map, string_keyed_map};
use super::{BoxEval, CATCH_ERROR, CATCH_NULL, Evaluator, SuperDefuse, This, apply_all, catch};
use crate::context::Context;

/// An element of a record expression (Go's `RecordElem`).
pub enum RecordElem {
    /// A field and its value (Go's `FieldElem`).
    Field(String, BoxEval),
    /// A spread of a record's fields (Go's `SpreadElem`).
    Spread(BoxEval),
    /// In a put record expression, a spread of the value being put into,
    /// which is always the first element (see [`RecordExpr::new_put`]).
    Base,
    /// In a put record expression, a field whose value is a nested put
    /// record expression, which puts into this field of the value being
    /// put into (see [`PutField`]).
    Put(String, Box<PutField>),
}

/// A nested put record expression: for `put a.b:=x`, the value of field
/// `a` is `{...this.a, b:x}`.  Go spells out `this.a` (and `this.a.b` a
/// level down, and so on), which makes a path d levels deep take d²
/// field names and accesses in all.  Here the value being put into at
/// each level is the field of the one a level up, so each level accesses
/// one field.
pub struct PutField {
    /// The access of the field (as `this.<name>`) in the value being put
    /// into a level up.
    dot: DotExpr,
    /// The record expression, whose value being put into is that field.
    rec: RecordExpr,
}

impl PutField {
    /// A put into field `name`, by the put record expression `rec`.
    pub fn new(rctx: &Arc<Context>, name: &str, rec: RecordExpr) -> PutField {
        let dot = DotExpr::new(rctx, DotEntity::Other(Box::new(This)), name, false, false);
        PutField { dot, rec }
    }
}

/// A record expression (Go's `recordExpr`).
pub struct RecordExpr {
    rctx: Arc<Context>,
    elems: Vec<RecordElem>,
    /// For defusing spread values.
    defuse: SuperDefuse,
    /// True for the put operator (see [`RecordExpr::new_put`]).
    put: bool,
}

impl RecordExpr {
    /// Go's `NewRecordExpr`.
    pub fn new(rctx: &Arc<Context>, elems: Vec<RecordElem>) -> RecordExpr {
        RecordExpr {
            rctx: rctx.clone(),
            elems,
            defuse: SuperDefuse::new(rctx),
            put: false,
        }
    }

    /// Go's `NewPutRecordExpr`: a record expression for the put operator,
    /// which starts by spreading the value being put into (a
    /// [`RecordElem::Base`] put in front of `elems`) and then adds
    /// `elems`.  When that value is a map with string keys, the result is
    /// the map with the fields' keys set rather than a record.  At the top
    /// level, the value being put into is `this`.
    pub fn new_put(rctx: &Arc<Context>, mut elems: Vec<RecordElem>) -> RecordExpr {
        elems.insert(0, RecordElem::Base);
        let mut rec = RecordExpr::new(rctx, elems);
        rec.put = true;
        rec
    }

    /// Go's `mapToRecords` method: a map with string keys spreads its keys
    /// as fields, so it becomes records.  Other values are unchanged.
    fn map_to_records(sctx: &superdb::Context, vec: &Any) -> Any {
        if let Some(m) = string_keyed_map(vec) {
            return map_to_records(sctx, &m);
        }
        if let Any::Union(u) = under(vec)
            && let TypeView::Union(types) = view(u.typ.under())
            && types.iter().any(is_string_keyed_map)
        {
            // Spread a map under a union (as eval_elems does for a record).
            return apply_all(
                APPLY_NONE,
                |vecs| RecordExpr::map_to_records(sctx, &vecs[0]),
                vec![Any::Dynamic(u.dynamic().clone())],
            );
        }
        vec.clone()
    }

    fn eval_elems(&self, vecs: &[Any]) -> Any {
        if self.put
            && let Some(m) = string_keyed_map(&vecs[0])
        {
            return self.put_map_from(1, &m, &vecs[1..]);
        }
        for (k, vec) in vecs.iter().enumerate() {
            if !matches!(self.elems[k], RecordElem::Spread(_) | RecordElem::Base) {
                continue;
            }
            if let Any::Union(u) = under(vec) {
                // As with field access, spread the value under a union so
                // that each record in the union contributes its fields.
                let mut vecs = vecs.to_vec();
                vecs[k] = Any::Dynamic(u.dynamic().clone());
                return apply_all(APPLY_NONE, |vecs| self.eval_elems(vecs), vecs);
            }
        }
        let mut fields = Fields::default();
        for (k, vec) in vecs.iter().enumerate() {
            // Catch just the errors and nulls (and missings), and don't wrap
            // the errors since they appear in the record expression, so
            // the context is obvious.
            let vec = catch(&self.rctx.sctx, CATCH_ERROR | CATCH_NULL, vec, "")
                .unwrap_or_else(|| vec.clone());
            match &self.elems[k] {
                RecordElem::Field(name, _) | RecordElem::Put(name, _) => {
                    // Only pure nones disappear in record expressions.
                    // Named nones survive in their named type.
                    if vec.typ() == Type::NONE {
                        fields.delete(name);
                        continue;
                    }
                    fields.add_or_update(name, vec);
                }
                RecordElem::Spread(_) | RecordElem::Base => fields.spread(&vec),
            }
        }
        // The record type fails if a field's type can't be translated into
        // the context, which happens only for a type nested more deeply
        // than readers take, so a query on values that were read can't
        // fail here.  It's an error value rather than a panic in case a
        // type ever gets here some other way.
        match self.rctx.sctx.lookup_type_record(fields.fields) {
            Ok(typ) => Record::new(typ, fields.vecs, vecs[0].len()).into(),
            Err(err) => {
                ErrorVec::new_string(&self.rctx.sctx, &err.to_string(), vecs[0].len()).into()
            }
        }
    }
}

/// The fields of the record being built, in order.
#[derive(Default)]
struct Fields {
    fields: Vec<Field>,
    indexes: HashMap<String, usize>,
    vecs: Vec<Any>,
}

impl Fields {
    fn add_or_update(&mut self, name: &str, vec: Any) {
        if let Some(&i) = self.indexes.get(name) {
            self.fields[i].ty = vec.typ();
            self.vecs[i] = vec;
            return;
        }
        self.indexes.insert(name.to_string(), self.fields.len());
        self.fields.push(Field::new(name, vec.typ()));
        self.vecs.push(vec);
    }

    fn delete(&mut self, name: &str) {
        let Some(i) = self.indexes.remove(name) else {
            return;
        };
        self.fields.remove(i);
        self.vecs.remove(i);
        for j in self.indexes.values_mut() {
            if *j > i {
                *j -= 1;
            }
        }
    }

    /// Go's `spread`: a value that isn't a record contributes no fields.
    fn spread(&mut self, vec: &Any) {
        match under(vec) {
            Any::Record(rec) => self.add_record(rec, None),
            Any::View(v) => {
                if let Any::Record(rec) = &v.any {
                    self.add_record(rec, Some(&v.index));
                }
            }
            c @ Any::Const(_) => {
                if let Any::Record(rec) = push_view_or_const(c) {
                    self.add_record(&rec, None);
                }
            }
            _ => {}
        }
    }

    fn add_record(&mut self, rec: &Record, index: Option<&[u32]>) {
        let TypeView::Record(fields) = view(rec.typ.under()) else {
            return;
        };
        for (k, f) in fields.iter().enumerate() {
            let vec = match index {
                Some(index) => pick(&rec.fields[k], index),
                None => rec.fields[k].clone(),
            };
            self.add_or_update(&f.name, vec);
        }
    }
}

impl RecordExpr {
    /// Go's `putMapFrom` (and `putMap`, which starts at 1): the maps of `m`
    /// with keys set by the elements of the expression starting at
    /// `self.elems[start]`, whose values are in `vecs`.  A field sets its
    /// key, and a spread sets the keys of its record's fields (e.g., for
    /// `put a:={...b}` into a map `a`, which merges `b`'s fields into `a`
    /// as it would for a record `a`).
    fn put_map_from(&self, start: usize, m: &Map, vecs: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        let mut names: Vec<String> = Vec::new();
        let mut values: Vec<Any> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        let mut set = |name: &str, vec: Any| {
            if let Some(&i) = index.get(name) {
                values[i] = vec;
                return;
            }
            index.insert(name.to_string(), names.len());
            names.push(name.to_string());
            values.push(vec);
        };
        for (k, vec) in vecs.iter().enumerate() {
            match &self.elems[start + k] {
                RecordElem::Field(name, _) | RecordElem::Put(name, _) => {
                    let vec = catch(sctx, CATCH_ERROR | CATCH_NULL, vec, "")
                        .unwrap_or_else(|| vec.clone());
                    set(name, vec);
                }
                RecordElem::Spread(_) | RecordElem::Base => {
                    let mut u = under(vec).clone();
                    if let Any::Union(union) = &u {
                        u = Any::Dynamic(union.dynamic().clone());
                    }
                    if let Any::Dynamic(_) = &u {
                        // The spread's fields vary by row, so put the keys
                        // so far and then put the rest for each of the
                        // spread's types.
                        let out = put_map(sctx, m, &names, &values);
                        let mut rest = vec![out, u];
                        rest.extend(vecs[k + 1..].iter().cloned());
                        let next = start + k;
                        return apply_all(
                            APPLY_NONE,
                            |vecs| match string_keyed_map(&vecs[0]) {
                                Some(m) => self.put_map_from(next, &m, &vecs[1..]),
                                None => vecs[0].clone(),
                            },
                            rest,
                        );
                    }
                    if let Any::Record(rec) = push_view_or_const(&u) {
                        for (j, f) in record_fields(&rec.typ).iter().enumerate() {
                            set(&f.name, rec.fields[j].clone());
                        }
                    }
                    // As for a record, a spread value that isn't a record
                    // adds no fields.
                }
            }
        }
        put_map(sctx, m, &names, &values)
    }
}

fn is_string_keyed_map(typ: &Type) -> bool {
    matches!(view(typ.under()), TypeView::Map(k, _) if *k.under() == Type::STRING)
}

impl RecordExpr {
    /// Evaluates the expression on `this`, where `base` is the value being
    /// put into (for a put record expression; ignored otherwise), defusing
    /// spread values with `defuse`.  Nested put record expressions share
    /// their parent's `defuse`, whose cache of which types have super
    /// types then serves every level: with a cache per level, each would
    /// check the whole type below it, d² checks in all for d levels.
    fn eval_at(&mut self, this: &Any, base: &Any, defuse: &mut SuperDefuse) -> Any {
        if self.elems.is_empty() {
            let typ = self.rctx.sctx.must_lookup_type_record(vec![]);
            return Record::new(typ, vec![], this.len()).into();
        }
        let mut elem_vecs = Vec::with_capacity(self.elems.len());
        for elem in self.elems.iter_mut() {
            let vec = match elem {
                RecordElem::Field(_, e) => e.eval(this),
                // The value being put into, which stays a map if it's a
                // map (see eval_elems).
                RecordElem::Base => defuse.eval(base),
                RecordElem::Put(_, p) => {
                    let base = p.dot.eval(base);
                    // Nested put record expressions recurse.
                    superdb_vector::stack::grow(|| p.rec.eval_at(this, &base, defuse))
                }
                RecordElem::Spread(e) => {
                    let vec = defuse.eval(&e.eval(this));
                    // A map with string keys spreads its keys as fields.
                    let sctx = &self.rctx.sctx;
                    apply_all(
                        APPLY_NONE,
                        |vecs| RecordExpr::map_to_records(sctx, &vecs[0]),
                        vec![vec],
                    )
                }
            };
            elem_vecs.push(vec);
        }
        apply_all(APPLY_NONE, |vecs| self.eval_elems(vecs), elem_vecs)
    }
}

impl Evaluator for RecordExpr {
    fn eval(&mut self, this: &Any) -> Any {
        let mut defuse = std::mem::replace(&mut self.defuse, SuperDefuse::new(&self.rctx));
        let out = self.eval_at(this, this, &mut defuse);
        self.defuse = defuse;
        out
    }
}

impl Drop for RecordExpr {
    /// Drops nested put record expressions without overflowing the stack.
    fn drop(&mut self) {
        let elems = std::mem::take(&mut self.elems);
        superdb_vector::stack::grow(|| drop(elems))
    }
}
