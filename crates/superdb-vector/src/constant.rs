//! Constant vectors: one value repeated.
//!
//! Go source: `vector/const.go`.

use crate::scode::{Addr, Builder, Prefix};
use crate::types::{Context, Type};
use crate::{
    Any, Bool, Bytes, BytesTable, Float, Int, Ip, Net, StringVec, TypeValue, Uint, Uuid,
    new_value_builder,
};

/// A vector of `len` copies of the value of a one-value vector (Go's
/// `Const`, which embeds that vector).
#[derive(Clone)]
pub struct Const {
    /// The vector holding the value.
    pub any: Any,
    pub(crate) len: u32,
}

impl Const {
    /// Go's `NewConst`.  A primitive value must be in a flat `vec`, not in a
    /// view, dictionary or constant, since casts and functions read it there.
    pub fn new(vec: Any, length: u32) -> Const {
        Const {
            any: vec,
            len: length,
        }
    }

    /// Go's `NewConstUint`.
    pub fn new_uint(typ: Type, v: u64, length: u32) -> Const {
        Const::new(Uint::new(typ, vec![v]).into(), length)
    }

    /// Go's `NewConstInt`.
    pub fn new_int(typ: Type, v: i64, length: u32) -> Const {
        Const::new(Int::new(typ, vec![v]).into(), length)
    }

    /// Go's `NewConstFloat`.
    pub fn new_float(typ: Type, v: f64, length: u32) -> Const {
        Const::new(Float::new(typ, vec![v]).into(), length)
    }

    /// Go's `NewConstBool`.
    pub fn new_bool(v: bool, length: u32) -> Const {
        let vec = if v {
            Bool::new_true(1)
        } else {
            Bool::new_false(1)
        };
        Const::new(vec.into(), length)
    }

    /// Go's `NewConstBytes`.
    pub fn new_bytes(v: &[u8], length: u32) -> Const {
        Const::new(Bytes::new(BytesTable::with_value(v)).into(), length)
    }

    /// Go's `NewConstString`.
    pub fn new_string(v: &str, length: u32) -> Const {
        Const::new(
            StringVec::new(BytesTable::with_value(v.as_bytes())).into(),
            length,
        )
    }

    /// Go's `NewConstIP`.
    pub fn new_ip(v: Addr, length: u32) -> Const {
        Const::new(Ip::new(vec![v]).into(), length)
    }

    /// Go's `NewConstUUID`.
    pub fn new_uuid(v: [u8; 16], length: u32) -> Const {
        Const::new(Uuid::new(vec![v]).into(), length)
    }

    /// Go's `NewConstNet`.
    pub fn new_net(v: Prefix, length: u32) -> Const {
        Const::new(Net::new(vec![v]).into(), length)
    }

    /// Go's `NewConstType`.
    pub fn new_type(sctx: &Context, typ: &Type, length: u32) -> Const {
        Const::new(
            TypeValue::new(sctx, std::slice::from_ref(typ)).into(),
            length,
        )
    }

    /// Go's `NewConstFromValue`: the value of type `typ` with body `body`.
    pub fn from_value(sctx: &Context, typ: &Type, body: &[u8], length: u32) -> Const {
        let mut b = new_value_builder(typ);
        b.write(body);
        Const::new(b.build(sctx), length)
    }

    /// Like [`Const::from_value`] for a `superdb` value.
    pub fn from_super_value(sctx: &Context, v: &superdb::Value, length: u32) -> Const {
        Const::from_value(sctx, &v.typ(sctx), &crate::types::encode_value(v), length)
    }

    pub(crate) fn serialize(&self, b: &mut Builder, slot: u32) {
        if slot >= self.len {
            panic!("const slot {slot} out of range {}", self.len);
        }
        self.any.serialize(b, 0);
    }
}

impl Drop for Const {
    /// Drops a deeply nested vector without overflowing the stack.
    fn drop(&mut self) {
        crate::stack::drop_parts(|| std::mem::replace(&mut self.any, crate::stack::placeholder()));
    }
}
