//! Vectors of records.
//!
//! Go source: `vector/record.go`.

use crate::scode::Builder;
use crate::types::{Type, TypeView, record_fields, view};
use crate::{Any, push_view_or_const};

/// A vector of `len` records of type `typ` whose fields are `fields`.
#[derive(Clone)]
pub struct Record {
    /// The record type.
    pub typ: Type,
    /// The vector of each field.
    pub fields: Vec<Any>,
    pub(crate) len: u32,
}

impl Record {
    /// Go's `NewRecord`.
    pub fn new(typ: Type, fields: Vec<Any>, length: u32) -> Record {
        Record {
            typ,
            fields,
            len: length,
        }
    }

    /// Returns the number of records.
    pub fn len(&self) -> u32 {
        self.len
    }

    /// Returns true if there are no records.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Go's `ChangeType`: the records with type `typ`, which must have the
    /// same fields with record fields changed recursively.
    pub fn change_type(&self, typ: &Type) -> Record {
        let mut fields = self.fields.clone();
        for (i, f) in record_fields(typ).iter().enumerate() {
            if let TypeView::Record(_) = view(&f.ty) {
                match push_view_or_const(&self.fields[i]) {
                    Any::Record(r) => fields[i] = r.change_type(&f.ty).into(),
                    _ => panic!("change_type: field {} isn't a record vector", f.name),
                }
            }
        }
        Record::new(typ.clone(), fields, self.len)
    }

    pub(crate) fn serialize(&self, b: &mut Builder, slot: u32) {
        b.begin_container();
        for f in &self.fields {
            f.serialize(b, slot);
        }
        b.end_container();
    }
}

impl Drop for Record {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| std::mem::take(&mut self.fields));
    }
}
