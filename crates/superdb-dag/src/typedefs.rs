//! The DAG's type table, `Main.types`.
//!
//! Go: `TypeDefs`, `NewTypeDefsFromBytes`, `TypeDefs.Bytes`, and
//! `TypeDefs.Serialization` in the root package's `context.go`.  The
//! semantic pass (`compiler/semantic/analyzer.go`, `getTypes`) serializes
//! the types that the query declares or refers to (e.g., `type foo=...`,
//! `<{x:foo}>`), and DAG nodes refer to them by type ID (e.g.,
//! [`TypeExpr::id`](crate::TypeExpr) and
//! [`AssertPath::type_id`](crate::AssertPath)).  An ID below
//! [`FIRST_COMPLEX_ID`] is a primitive type's, and the ID of the kth typedef
//! in the table is `FIRST_COMPLEX_ID + k`.
//!
//! The serialization is the number of typedefs, then the offset of each
//! typedef in the typedef section, then the typedef section, where the
//! count and offsets are uvarints.  A typedef is encoded as in a BSUP types
//! frame except that a named type's inner type ID is a fixed 4-byte
//! big-endian integer (Go's `AppendFixedID`), so it can be backfilled for
//! recursive types.  Empty bytes is an empty table.
//!
//! The typedefs are opaque here: [`TypeDefs`] checks and splits the table
//! but doesn't decode a typedef into a `superdb::Type`.  (superdb's typedef
//! decoder is private and decodes a BSUP frame's typedefs, whose named
//! types differ; decoding these is for the runtime track.)

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, Visitor};
use superdb::{Type, Value};

use crate::marshal::Marshal;

/// The type ID of the first complex type (Go's `IDTypeComplex`).
pub const FIRST_COMPLEX_ID: u32 = 48;

/// A serialized table of typedefs (see the module docs).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TypeDefs(pub Vec<u8>);

impl TypeDefs {
    /// Returns the serialization.
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }

    /// Returns the offsets of the typedefs in the typedef section, with the
    /// section's length last, and the section, or `None` if the table is
    /// malformed (Go: `NewTypeDefsFromBytes`).
    fn parse(&self) -> Option<(Vec<usize>, &[u8])> {
        let mut b = self.0.as_slice();
        if b.is_empty() {
            return Some((vec![0], b));
        }
        let n = uvarint(&mut b)?;
        // Each offset takes at least one byte.
        if n > b.len() as u64 {
            return None;
        }
        let n = n as usize;
        let mut offsets = Vec::with_capacity(n + 1);
        for i in 0..n {
            let off = uvarint(&mut b)?;
            if off > u32::MAX as u64 {
                return None;
            }
            let off = off as usize;
            // The first typedef starts the section and each typedef takes
            // at least one byte.
            if (i == 0 && off != 0) || (i > 0 && off <= offsets[i - 1]) {
                return None;
            }
            offsets.push(off);
        }
        if b.len() > u32::MAX as usize || (n > 0 && b.len() <= offsets[n - 1]) {
            return None;
        }
        offsets.push(b.len());
        Some((offsets, b))
    }

    /// Returns the number of typedefs, or `None` if the table is malformed.
    pub fn ntypes(&self) -> Option<usize> {
        self.parse().map(|(offsets, _)| offsets.len() - 1)
    }

    /// Returns the encoding of the typedef for type ID `id`, or `None` if
    /// `id` isn't the ID of a typedef in the table or the table is
    /// malformed (Go: `TypeDefs.Serialization`).
    pub fn serialization(&self, id: u32) -> Option<&[u8]> {
        let (offsets, section) = self.parse()?;
        let slot = id.checked_sub(FIRST_COMPLEX_ID)? as usize;
        if slot + 1 >= offsets.len() {
            return None;
        }
        Some(&section[offsets[slot]..offsets[slot + 1]])
    }
}

fn uvarint(b: &mut &[u8]) -> Option<u64> {
    let mut x = 0u64;
    for (i, &c) in b.iter().enumerate().take(10) {
        if i == 9 && c > 1 {
            return None;
        }
        x |= u64::from(c & 0x7f) << (7 * i);
        if c < 0x80 {
            *b = &b[i + 1..];
            return Some(x);
        }
    }
    None
}

impl<'de> Deserialize<'de> for TypeDefs {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<TypeDefs, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = TypeDefs;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("bytes")
            }
            fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<TypeDefs, E> {
                Ok(TypeDefs(v.to_vec()))
            }
        }
        d.deserialize_byte_buf(V)
    }
}

/// Go's `[]byte`, which marshals as `bytes`.
impl Marshal for TypeDefs {
    fn lookup_type(_: &superdb::Marshaler) -> superdb::Result<Type> {
        Ok(Type::BYTES)
    }
    fn encode_any(&self, _: &superdb::Marshaler) -> superdb::Result<Value> {
        Ok(Value::Bytes(self.0.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The table Go writes for `type foo={a:int64,b:[string]} values <foo>,
    /// <{x:foo}>`: foo, [string], {a:int64,b:[string]}, {x:foo}.
    const FOO: &[u8] = &[
        0x04, 0x00, 0x09, 0x0b, 0x13, // count and offsets
        0x07, 0x03, b'f', b'o', b'o', 0x00, 0x00, 0x00, 0x32, // foo=(50)
        0x01, 0x1d, // [string]
        0x00, 0x02, 0x01, b'a', 0x08, 0x01, b'b', 0x31, // {a:int64,b:(49)}
        0x00, 0x01, 0x01, b'x', 0x30, // {x:(48)}
    ];

    #[test]
    fn split() {
        let t = TypeDefs(FOO.to_vec());
        assert_eq!(t.ntypes(), Some(4));
        assert_eq!(t.serialization(47), None);
        assert_eq!(t.serialization(49), Some(&[0x01, 0x1d][..]));
        assert_eq!(
            t.serialization(51),
            Some(&[0x00, 0x01, 0x01, b'x', 0x30][..])
        );
        assert_eq!(t.serialization(52), None);
    }

    #[test]
    fn empty() {
        let t = TypeDefs::default();
        assert_eq!(t.ntypes(), Some(0));
        assert_eq!(t.serialization(48), None);
    }

    #[test]
    fn malformed() {
        // Offsets not increasing, first offset not zero, count too big,
        // last typedef empty.
        for b in [
            &[0x02, 0x00, 0x00, 0x01, 0x02][..],
            &[0x01, 0x01, 0x01, 0x02],
            &[0x09, 0x00],
            &[0x02, 0x00, 0x01, 0x01],
        ] {
            assert_eq!(TypeDefs(b.to_vec()).ntypes(), None, "{b:?}");
        }
    }
}
