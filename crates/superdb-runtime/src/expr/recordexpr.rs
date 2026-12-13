//! Record expressions (Go's `runtime/expr/recordexpr.go`).
//!
//! Not ported yet: the put operator's record expressions
//! (`NewPutRecordExpr`), and spreading a map with string keys, which is
//! reported as unsupported.

use std::collections::HashMap;
use std::sync::Arc;

use superdb::Field;
use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{APPLY_NONE, Any, Error as ErrorVec, Record, pick, push_view_or_const, under};

use super::{
    BoxEval, CATCH_ERROR, CATCH_NULL, Evaluator, SuperDefuse, apply_all, catch, unsupported,
};
use crate::context::Context;

/// An element of a record expression (Go's `RecordElem`).
pub enum RecordElem {
    /// A field and its value (Go's `FieldElem`).
    Field(String, BoxEval),
    /// A spread of a record's fields (Go's `SpreadElem`).
    Spread(BoxEval),
}

/// A record expression (Go's `recordExpr`).
pub struct RecordExpr {
    rctx: Arc<Context>,
    elems: Vec<RecordElem>,
    /// For defusing spread values.
    defuse: SuperDefuse,
}

impl RecordExpr {
    /// Go's `NewRecordExpr`.
    pub fn new(rctx: &Arc<Context>, elems: Vec<RecordElem>) -> RecordExpr {
        RecordExpr {
            rctx: rctx.clone(),
            elems,
            defuse: SuperDefuse::new(rctx),
        }
    }

    /// Go's `mapToRecords`: a map with string keys spreads its keys as
    /// fields.
    fn map_to_records(rctx: &Context, vec: &Any) -> Any {
        if is_string_keyed_map(&vec.typ()) {
            return unsupported(rctx, "spreading a map", vec.len());
        }
        if let TypeView::Union(types) = view(&vec.typ().under().clone())
            && types.iter().any(is_string_keyed_map)
        {
            return unsupported(rctx, "spreading a map", vec.len());
        }
        vec.clone()
    }

    fn eval_elems(&self, vecs: &[Any]) -> Any {
        for (k, vec) in vecs.iter().enumerate() {
            if !matches!(self.elems[k], RecordElem::Spread(_)) {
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
                RecordElem::Field(name, _) => {
                    // Only pure nones disappear in record expressions.
                    // Named nones survive in their named type.
                    if vec.typ() == Type::NONE {
                        fields.delete(name);
                        continue;
                    }
                    fields.add_or_update(name, vec);
                }
                RecordElem::Spread(_) => fields.spread(&vec),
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

fn is_string_keyed_map(typ: &Type) -> bool {
    matches!(view(typ.under()), TypeView::Map(k, _) if *k.under() == Type::STRING)
}

impl Evaluator for RecordExpr {
    fn eval(&mut self, this: &Any) -> Any {
        if self.elems.is_empty() {
            let typ = self.rctx.sctx.must_lookup_type_record(vec![]);
            return Record::new(typ, vec![], this.len()).into();
        }
        let mut elem_vecs = Vec::with_capacity(self.elems.len());
        for elem in &mut self.elems {
            let vec = match elem {
                RecordElem::Field(_, e) => e.eval(this),
                RecordElem::Spread(e) => {
                    let vec = self.defuse.eval(&e.eval(this));
                    let rctx = &self.rctx;
                    apply_all(
                        APPLY_NONE,
                        |vecs| RecordExpr::map_to_records(rctx, &vecs[0]),
                        vec![vec],
                    )
                }
            };
            elem_vecs.push(vec);
        }
        apply_all(APPLY_NONE, |vecs| self.eval_elems(vecs), elem_vecs)
    }
}
