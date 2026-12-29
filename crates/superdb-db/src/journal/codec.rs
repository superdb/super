//! Reading and writing the BSUP of the database's metadata files.
//!
//! A value is written with [`superdb::Marshaler`], with its types in the
//! scopes of their Go packages (`superdb.ai/db/journal`,
//! `superdb.ai/db/tables`, `superdb.ai/order`, ...), and read back field by
//! field with [`Fields`].  Readers look at the scopes and names of types and
//! at the fields they need, and not at a type's version, so adding a field
//! to a type doesn't keep an older reader from reading it.

use superdb::bsup;
use superdb::marshal::{GoType, TypeStyle};
use superdb::{Marshal, Marshaler, Value};
use superdb_dag::Uuid;

use crate::error::{Error, Result};

/// A [`superdb::Error`] as the database's.
pub(crate) fn sd_err(e: superdb::Error) -> Error {
    Error::other(e.to_string())
}

/// A marshaler that puts types in the scopes of their Go packages.
pub(crate) fn marshaler() -> Marshaler {
    let mut m = Marshaler::new(&superdb::Context::new());
    m.decorate(TypeStyle::Scoped);
    m
}

/// Marshals `v` as Go's `bsupbytes.Writer.Write` does.
pub(crate) fn marshal<T: Marshal + ?Sized>(m: &Marshaler, v: &T) -> Result<Value> {
    m.marshal(v).map_err(sd_err)
}

/// The BSUP of `vals`, as one stream.
pub(crate) fn to_bsup(vals: &[Value]) -> Result<Vec<u8>> {
    let mut w = bsup::Writer::new(Vec::new());
    for v in vals {
        w.write_value(v).map_err(sd_err)?;
    }
    w.finish().map_err(sd_err)
}

/// The values of the BSUP stream `b`.
pub(crate) fn from_bsup(b: &[u8]) -> Result<Vec<Value>> {
    let mut r = bsup::Reader::new(b);
    let mut vals = Vec::new();
    while let Some(v) = r.next_value().map_err(sd_err)? {
        vals.push(v);
    }
    Ok(vals)
}

/// The Go type `name` whose named type is in `scope`.
pub(crate) const fn go_type(name: &'static str, scope: &'static str) -> Option<GoType> {
    Some(GoType { name, scope })
}

/// The scope and name of `v`'s named type, if it has one.
pub(crate) fn type_name(v: &Value) -> Option<(&str, &str)> {
    match v {
        Value::Named(n, _) => Some((n.scope(), n.name())),
        _ => None,
    }
}

/// `v` without any named types around it.
pub(crate) fn unnamed(mut v: &Value) -> &Value {
    while let Value::Named(_, inner) = v {
        v = inner;
    }
    v
}

/// The fields of a record that unmarshals into a Go struct, for reading
/// them by name and type as Go's unmarshaler does.
pub(crate) struct Fields<'a> {
    what: &'static str,
    fields: &'a [(String, Value)],
}

impl<'a> Fields<'a> {
    /// The fields of `v`, a record (perhaps of a named type), which
    /// unmarshals into `what` (a Go type's name, for errors).
    pub(crate) fn new(v: &'a Value, what: &'static str) -> Result<Fields<'a>> {
        match unnamed(v) {
            Value::Record(fields) => Ok(Fields { what, fields }),
            _ => Err(Error::other(format!("cannot unmarshal {v} into {what}"))),
        }
    }

    fn err(&self, name: &str, v: &Value) -> Error {
        Error::other(format!(
            "cannot unmarshal {v} into field {name} of {}",
            self.what
        ))
    }

    /// The field `name`, without named types.
    pub(crate) fn get(&self, name: &str) -> Result<&'a Value> {
        self.fields
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| unnamed(v))
            .ok_or_else(|| {
                Error::other(format!(
                    "{}: no field {}",
                    self.what,
                    superdb_sio::go_quote(name.as_bytes())
                ))
            })
    }

    pub(crate) fn string(&self, name: &str) -> Result<String> {
        match self.get(name)? {
            Value::String(s) => Ok(s.clone()),
            v => Err(self.err(name, v)),
        }
    }

    pub(crate) fn uint64(&self, name: &str) -> Result<u64> {
        match self.get(name)? {
            Value::Uint64(n) => Ok(*n),
            v => Err(self.err(name, v)),
        }
    }

    pub(crate) fn int64(&self, name: &str) -> Result<i64> {
        match self.get(name)? {
            Value::Int64(n) => Ok(*n),
            v => Err(self.err(name, v)),
        }
    }

    pub(crate) fn bool(&self, name: &str) -> Result<bool> {
        match self.get(name)? {
            Value::Bool(b) => Ok(*b),
            v => Err(self.err(name, v)),
        }
    }

    /// A Go `[]byte`, which is nil (empty) for null.
    pub(crate) fn bytes(&self, name: &str) -> Result<Vec<u8>> {
        match self.get(name)? {
            Value::Bytes(b) => Ok(b.clone()),
            Value::Null => Ok(Vec::new()),
            v => Err(self.err(name, v)),
        }
    }

    pub(crate) fn uuid(&self, name: &str) -> Result<Uuid> {
        match self.get(name)? {
            Value::Uuid(b) => Ok(Uuid(*b)),
            v => Err(self.err(name, v)),
        }
    }

    /// A Go `nano.Ts`.
    pub(crate) fn ts(&self, name: &str) -> Result<superdb::Timestamp> {
        match self.get(name)? {
            Value::Timestamp(t) => Ok(superdb::Timestamp(*t)),
            v => Err(self.err(name, v)),
        }
    }

    /// The elements of an array field, which are none for null (a Go nil
    /// slice).
    pub(crate) fn array(&self, name: &str) -> Result<&'a [Value]> {
        match self.get(name)? {
            Value::Array(_, vals) => Ok(vals),
            Value::Null => Ok(&[]),
            v => Err(self.err(name, v)),
        }
    }
}

/// Go's `nano.Now`.
pub(crate) fn now() -> superdb::Timestamp {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    superdb::Timestamp(d.as_nanos() as i64)
}
