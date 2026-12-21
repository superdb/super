//! Shapes: a hash of the type a JSON value has as the value reader reads
//! it, computed by a parse that builds nothing.
//!
//! The member of a union that a record or array is cast to depends on the
//! value's whole type (see [`crate::expr::cast::union_choice`]), which isn't
//! known until the value has been read.  So before the builder builds a
//! record or array into a union, it hashes the value's type with this
//! parse and looks the hash up in a cache of choices; only for a type it
//! hasn't seen does it read the value's type for real (see
//! [`superdb_sio::jsonio::value_type`]) and ask the cast.
//!
//! The hash is a function of the type: an object hashes its keys (as the
//! reader converts them) and its values' hashes in order, and an array the
//! distinct hashes of its elements in sorted order (its element type is
//! their union, a set), with no elements being `none` and one type being
//! that type.  It's 128 bits with random keys, so two types that hash the
//! same are as unlikely as a collision of two random 128-bit numbers.

use std::hash::{BuildHasher, Hasher as _};

use superdb_sio::jsonio::to_string;
use superdb_sio::sonic::ParsingError;
use superdb_sio::sonic::visitor::{Visitor, preorder};

/// A shape: the hash of a type.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub(super) struct Shape(u64, u64);

/// The keys of the hash, random per process.
#[derive(Clone, Copy)]
pub(super) struct Keys {
    mul: [u64; 2],
    scalars: [Shape; 5],
    obj: Shape,
    arr: Shape,
}

impl Keys {
    pub(super) fn new() -> Keys {
        let rs = std::collections::hash_map::RandomState::new();
        let mut word = |i: u64| {
            let mut h = rs.build_hasher();
            h.write_u64(i);
            h.finish()
        };
        // Odd multipliers.
        let mul = [word(1) | 1, word(2) | 1];
        let s = |i: u64, w: &mut dyn FnMut(u64) -> u64| Shape(w(2 * i + 3), w(2 * i + 4));
        let scalars = [
            s(0, &mut word),
            s(1, &mut word),
            s(2, &mut word),
            s(3, &mut word),
            s(4, &mut word),
        ];
        Keys {
            mul,
            scalars,
            obj: s(5, &mut word),
            arr: s(6, &mut word),
        }
    }

    #[inline]
    fn mix(&self, h: Shape, w: u64) -> Shape {
        Shape(fold(h.0 ^ w, self.mul[0]), fold(h.1 ^ w, self.mul[1]))
    }

    #[inline]
    fn mix_shape(&self, h: Shape, s: Shape) -> Shape {
        Shape(
            fold(h.0 ^ s.0, self.mul[0]),
            fold(h.1 ^ s.1, self.mul[1].rotate_left(17) | 1),
        )
    }

    fn mix_bytes(&self, mut h: Shape, mut b: &[u8]) -> Shape {
        h = self.mix(h, b.len() as u64);
        while b.len() >= 8 {
            h = self.mix(h, u64::from_le_bytes(b[..8].try_into().unwrap()));
            b = &b[8..];
        }
        if !b.is_empty() {
            let mut w = [0u8; 8];
            w[..b.len()].copy_from_slice(b);
            h = self.mix(h, u64::from_le_bytes(w));
        }
        h
    }
}

/// The folded multiply of foldhash and wyhash.
#[inline]
fn fold(a: u64, b: u64) -> u64 {
    let p = u128::from(a) * u128::from(b);
    (p as u64) ^ ((p >> 64) as u64)
}

/// The parse that computes a shape.
pub(super) struct Hasher {
    keys: Keys,
    /// The open objects' hashes so far and the open arrays' starts in
    /// `elems`.
    stack: Vec<Frame>,
    /// The elements' shapes of the open arrays.
    elems: Vec<Shape>,
    out: Option<Shape>,
}

enum Frame {
    Obj(Shape),
    Arr(usize),
}

impl Hasher {
    pub(super) fn new(keys: Keys) -> Hasher {
        Hasher {
            keys,
            stack: Vec::new(),
            elems: Vec::new(),
            out: None,
        }
    }

    /// The shape of the first JSON value in `src`, or `None` if it isn't
    /// valid (the builder's own parse then finds the error).
    pub(super) fn shape(&mut self, src: &[u8]) -> Option<Shape> {
        self.stack.clear();
        self.elems.clear();
        self.out = None;
        preorder(src, self).ok()?;
        self.out
    }

    #[inline]
    fn attach(&mut self, s: Shape) {
        match self.stack.last_mut() {
            None => self.out = Some(s),
            Some(Frame::Obj(h)) => *h = self.keys.mix_shape(*h, s),
            Some(Frame::Arr(_)) => self.elems.push(s),
        }
    }

    #[inline]
    fn scalar(&mut self, k: usize) -> Result<(), ParsingError> {
        self.attach(self.keys.scalars[k]);
        Ok(())
    }
}

impl Visitor for Hasher {
    type Error = ParsingError;

    fn on_null(&mut self) -> Result<(), ParsingError> {
        self.scalar(super::plan::K_NULL)
    }

    fn on_bool(&mut self, _: bool) -> Result<(), ParsingError> {
        self.scalar(super::plan::K_BOOL)
    }

    fn on_string(&mut self, _: &[u8]) -> Result<(), ParsingError> {
        self.scalar(super::plan::K_STRING)
    }

    fn on_int64(&mut self, _: i64) -> Result<(), ParsingError> {
        self.scalar(super::plan::K_INT)
    }

    fn on_float64(&mut self, _: f64) -> Result<(), ParsingError> {
        self.scalar(super::plan::K_FLOAT)
    }

    fn on_object_begin(&mut self) -> Result<(), ParsingError> {
        self.stack.push(Frame::Obj(self.keys.obj));
        Ok(())
    }

    fn on_object_key(&mut self, key: &[u8]) -> Result<(), ParsingError> {
        let Some(Frame::Obj(h)) = self.stack.last_mut() else {
            unreachable!("key outside an object")
        };
        // Keys are hashed as the reader converts them (invalid UTF-8 as
        // U+FFFD), since that's their name in the type.
        *h = if std::str::from_utf8(key).is_ok() {
            self.keys.mix_bytes(*h, key)
        } else {
            self.keys.mix_bytes(*h, to_string(key).as_bytes())
        };
        Ok(())
    }

    fn on_object_end(&mut self) -> Result<(), ParsingError> {
        let Some(Frame::Obj(h)) = self.stack.pop() else {
            unreachable!("object end outside an object")
        };
        // The end is marked, so a record's hash isn't a prefix of
        // another's.
        let h = self.keys.mix(h, u64::MAX);
        self.attach(h);
        Ok(())
    }

    fn on_array_begin(&mut self) -> Result<(), ParsingError> {
        self.stack.push(Frame::Arr(self.elems.len()));
        Ok(())
    }

    fn on_array_end(&mut self) -> Result<(), ParsingError> {
        let Some(Frame::Arr(start)) = self.stack.pop() else {
            unreachable!("array end outside an array")
        };
        let elems = &mut self.elems[start..];
        elems.sort_unstable();
        let mut h = self.keys.arr;
        let mut prev = None;
        let mut distinct = 0u64;
        for &e in elems.iter() {
            if prev != Some(e) {
                h = self.keys.mix_shape(h, e);
                distinct += 1;
                prev = Some(e);
            }
        }
        // No elements is [none], one type is [T] and more is [T1|T2|...],
        // so the count of distinct types is part of the hash.
        let h = self.keys.mix(h, distinct);
        self.elems.truncate(start);
        self.attach(h);
        Ok(())
    }
}
