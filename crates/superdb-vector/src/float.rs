//! Vectors of floats.
//!
//! Go source: `vector/float.go`.

use crate::scode::{self, Builder};
use crate::types::{Primitive, Type, TypeView, view};
use crate::{Any, format, under};

/// A vector of floats of type `typ`.
#[derive(Clone, Debug)]
pub struct Float {
    /// The type of the values (float16, float32 or float64).
    pub typ: Type,
    /// The values.
    pub values: Vec<f64>,
}

impl Float {
    /// Go's `NewFloat`.
    pub fn new(typ: Type, values: Vec<f64>) -> Float {
        Float { typ, values }
    }

    /// Go's `NewFloatEmpty`: an empty vector with capacity `length`.
    pub fn new_empty(typ: Type, length: u32) -> Float {
        Float::new(typ, Vec::with_capacity(length as usize))
    }

    /// Appends `v`.
    pub fn append(&mut self, v: f64) {
        self.values.push(v);
    }

    /// Returns the number of values.
    pub fn len(&self) -> u32 {
        self.values.len() as u32
    }

    /// Returns true if there are no values.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Returns the value at `slot`.
    pub fn value(&self, slot: u32) -> f64 {
        self.values[slot as usize]
    }

    pub(crate) fn serialize(&self, b: &mut Builder, slot: u32) {
        let v = self.values[slot as usize];
        match view(&self.typ) {
            TypeView::Primitive(Primitive::Float16) => b.append(&scode::encode_float16(v as f32)),
            TypeView::Primitive(Primitive::Float32) => b.append(&scode::encode_float32(v as f32)),
            TypeView::Primitive(Primitive::Float64) => b.append(&scode::encode_float64(v)),
            _ => panic!("bad float type {}", self.typ),
        }
    }
}

/// Go's `FloatValue`: the value at `slot` of `vec`, which must be of kind
/// [`Kind::Float`](crate::Kind::Float).
pub fn float_value(vec: &Any, slot: u32) -> f64 {
    match under(vec) {
        Any::Float(v) => v.value(slot),
        Any::Const(v) => float_value(&v.any, 0),
        Any::Dict(v) => float_value(&v.any, u32::from(v.index[slot as usize])),
        Any::Dynamic(v) => float_value(
            &v.values[v.tags[slot as usize] as usize],
            v.forward_tag_map()[slot as usize],
        ),
        Any::View(v) => float_value(&v.any, v.index[slot as usize]),
        vec => panic!("float_value: {}", format(vec)),
    }
}
