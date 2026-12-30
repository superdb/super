//! Data objects: the files that hold a table's values, and their metadata
//! in commits.
//!
//! Go: `db/data` (`object.go`, `partition.go`), plus the order in which
//! the lister returns objects (`sortObjects` in `runtime/op/lister.go`).
//!
//! Left out of the port: Go's `FileKind` and `FileMatch`, which nothing
//! calls (their regexp matches 27-character KSUIDs and never yields a
//! kind), and `Object.Remove`, which nothing calls either (its prefix,
//! `data/<id>`, names no file, so it deletes nothing on files).

use std::collections::HashSet;
use std::fmt;

use superdb::marshal::GoType;
use superdb::{Context, Marshal, Marshaler, Type, Value};
use superdb_dag::{Uuid, Which};

use crate::error::{Error, Result};
use crate::extent::{Span, ValueCompare};
use crate::storage::Uri;

/// Go's `data.DefaultObjectCap`: the default size of a data object.
pub const DEFAULT_OBJECT_CAP: u64 = 1024 * 1024;

/// The scope of the types of data objects.
pub(crate) const PKG: &str = "superdb.ai/db/data";

/// A data object's metadata (Go's `data.Object`): an object holds an
/// ordered sequence of values sorted by the table's sort key, `min` and
/// `max` are the least and greatest sort keys in it, `count` is the
/// number of values and `size` the object's size in storage.
///
/// `typ` is the fused type of the values, or `None` if unknown (the object
/// predates the field).  It's a type of whichever context read or made
/// the object, so translate it before mixing it with other types.
#[derive(Clone, Debug)]
pub struct Object {
    pub id: Uuid,
    pub typ: Option<Type>,
    pub min: Value,
    pub max: Value,
    pub count: u64,
    pub size: i64,
}

impl Object {
    /// Go's `NewObject`: an object with a new ID and min and max missing.
    pub fn new() -> Object {
        Object {
            id: new_id(),
            typ: None,
            min: Value::Missing,
            max: Value::Missing,
            count: 0,
            size: 0,
        }
    }

    /// Go's `IsZero`.
    pub fn is_zero(&self) -> bool {
        self.id == Uuid::default()
    }

    /// The size of the object's frames in storage.
    pub(crate) fn stored(&self) -> u64 {
        self.size.max(0) as u64
    }

    /// Go's `Span`: the span of the object's sort keys in `order`.
    pub fn span(&self, order: Which) -> Span {
        Span::from_order(self.min.clone(), self.max.clone(), order)
    }

    /// Go's `ObjectPrefix`: the prefix of the object's files under `path`.
    pub fn object_prefix(&self, path: &Uri) -> Uri {
        path.join(&self.id.to_string())
    }

    /// Go's `Object.URI`: the object's file under `path`.
    pub fn uri(&self, path: &Uri) -> Uri {
        uri(path, self.id)
    }

    /// Unmarshals a `data.Object` value as Go's unmarshaler does, reading
    /// `min` and `max` from the values in their `super(all)` values.
    pub fn from_value(v: &Value) -> Result<Object> {
        let rec = Fields::of(v, (PKG, "Object"))?;
        Ok(Object {
            id: rec.uuid("id")?,
            typ: match rec.get("type") {
                None | Some(Value::Null) => None,
                Some(Value::Type(t)) => Some(t.clone()),
                Some(_) => return Err(rec.bad("type")),
            },
            min: rec.super_value("min")?,
            max: rec.super_value("max")?,
            count: match rec.get("count") {
                Some(Value::Uint64(n)) => *n,
                None | Some(Value::Null) => 0,
                Some(_) => return Err(rec.bad("count")),
            },
            size: match rec.get("size") {
                Some(Value::Int64(n)) => *n,
                None | Some(Value::Null) => 0,
                Some(_) => return Err(rec.bad("size")),
            },
        })
    }
}

impl Default for Object {
    fn default() -> Object {
        Object {
            id: Uuid::default(),
            typ: None,
            min: Value::Null,
            max: Value::Null,
            count: 0,
            size: 0,
        }
    }
}

/// Go's `Object.String`: `<id> <count> value(s) in <size> data bytes`.
impl fmt::Display for Object {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = if self.count == 1 { "" } else { "s" };
        write!(
            f,
            "{} {} value{s} in {} data bytes",
            self.id, self.count, self.size
        )
    }
}

/// Go's `Object.Equal`: objects are equal if their IDs are.
impl PartialEq for Object {
    fn eq(&self, other: &Object) -> bool {
        self.id == other.id
    }
}

impl Marshal for Object {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![
            ("id", m.lookup_type::<Uuid>()?),
            ("type", m.lookup_type::<Type>()?),
            ("min", m.lookup_type::<Value>()?),
            ("max", m.lookup_type::<Value>()?),
            ("count", m.lookup_type::<u64>()?),
            ("size", m.lookup_type::<i64>()?),
        ])
    }

    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("id", m.encode_value(&self.id)?),
            ("type", m.encode_value(&self.typ)?),
            ("min", m.encode_value(&self.min)?),
            ("max", m.encode_value(&self.max)?),
            ("count", m.encode_value(&self.count)?),
            ("size", m.encode_value(&self.size)?),
        ])
    }

    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "Object",
            scope: PKG,
        })
    }
}

/// Go's `data.URI`: the file of data object `id` under `path`.
pub fn uri(path: &Uri, id: Uuid) -> Uri {
    path.join(&format!("{id}.bsup"))
}

/// Go's `uuid.NewV7`: a new UUIDv7, for commits and data objects.
pub fn new_id() -> Uuid {
    Uuid(*uuid::Uuid::now_v7().as_bytes())
}

/// Go's `FusedType`: the fused type of the values of `objects`, in
/// `sctx`.  It's `None` if `objects` is empty or any object's type is
/// unknown, since then the type of the whole can't be known.
pub fn fused_type(sctx: &Context, objects: &[&Object]) -> Result<Option<Type>> {
    if objects.is_empty() {
        return Ok(None);
    }
    let mut fuser = superdb::Fuser::new(sctx);
    // Skip translating a type seen already.  (A type's interior
    // mutability is its lazily computed parts, which don't change its
    // hash.)
    #[allow(clippy::mutable_key_type)]
    let mut seen = HashSet::new();
    for o in objects {
        let Some(typ) = &o.typ else {
            return Ok(None);
        };
        if !seen.insert(typ.clone()) {
            continue;
        }
        let typ = sctx
            .translate_type(typ)
            .map_err(|e| Error::other(format!("data object {}: {e}", o.id)))?;
        fuser
            .fuse(&typ)
            .map_err(|e| Error::other(format!("data object {}: {e}", o.id)))?;
    }
    Ok(fuser.fused_type())
}

/// Sorts objects as Go's lister does (`sortObjects`): by their first sort
/// key in `order`, then by their last, keeping the given order of objects
/// whose keys are equal.
///
/// Go's less function also treats first keys that compare equal but have
/// different bodies (e.g., `1` and `1.0`) as unordered without looking at
/// the last keys, and last keys with the same bodies as equal whatever
/// their types.  That isn't a consistent order (Rust's sort may panic on
/// one), so this compares keys only by value.
pub fn sort_objects<T: std::borrow::Borrow<Object>>(objects: &mut [T], order: Which) {
    let cmp = ValueCompare::nulls_max(order);
    objects.sort_by(|a, b| {
        let (a, b) = (a.borrow(), b.borrow());
        let (afrom, ato, bfrom, bto) = match order {
            Which::Asc => (&a.min, &a.max, &b.min, &b.max),
            Which::Desc => (&a.max, &a.min, &b.max, &b.min),
        };
        cmp.compare(afrom, bfrom)
            .then_with(|| cmp.compare(ato, bto))
    });
}

/// Orders objects as Go's `NewListerFromObjects` does: by ID (which is
/// write order), then, if the table has a sort key in `order`, by key
/// range (see [`sort_objects`]), keeping write order for equal ranges.
pub fn lister_order<T: std::borrow::Borrow<Object>>(objects: &mut [T], order: Option<Which>) {
    objects.sort_by_key(|a| a.borrow().id);
    if let Some(order) = order {
        sort_objects(objects, order);
    }
}

/// A logical view of the values in a span of sort keys, stored in one or
/// more data objects (Go's `data.Partition`), so a scan reads the objects
/// and only the span of each that's needed.
#[derive(Clone, Debug)]
pub struct Partition {
    pub min: Value,
    pub max: Value,
    /// `None` is Go's nil slice, which makes the partition zero.
    pub objects: Option<Vec<Object>>,
}

impl Default for Partition {
    fn default() -> Partition {
        Partition {
            min: Value::Null,
            max: Value::Null,
            objects: None,
        }
    }
}

impl Partition {
    /// Go's `IsZero`.
    pub fn is_zero(&self) -> bool {
        self.objects.is_none()
    }

    /// Go's `FormatRangeOf`: the partition's range and that of its
    /// `index`th object.
    pub fn format_range_of(&self, index: usize) -> String {
        let o = &self.objects.as_ref().expect("partition has objects")[index];
        format!(
            "[{}-{},{}-{}]",
            sup(&self.min),
            sup(&self.max),
            sup(&o.min),
            sup(&o.max)
        )
    }

    /// Go's `FormatRange`.
    pub fn format_range(&self) -> String {
        format!("[{}-{}]", sup(&self.min), sup(&self.max))
    }
}

impl Partition {
    /// Unmarshals a `data.Partition` value as Go's unmarshaler does.
    pub fn from_value(v: &Value) -> Result<Partition> {
        let rec = Fields::of(v, (PKG, "Partition"))?;
        let objects = match rec.get("objects") {
            None | Some(Value::Null) => None,
            Some(Value::Array(_, vals)) => Some(
                vals.iter()
                    .map(Object::from_value)
                    .collect::<Result<Vec<_>>>()?,
            ),
            Some(_) => return Err(rec.bad("objects")),
        };
        Ok(Partition {
            min: rec.super_value("min")?,
            max: rec.super_value("max")?,
            objects,
        })
    }
}

impl Marshal for Partition {
    fn lookup_type(m: &Marshaler) -> superdb::Result<Type> {
        m.lookup_type_record(vec![
            ("min", m.lookup_type::<Value>()?),
            ("max", m.lookup_type::<Value>()?),
            ("objects", m.lookup_type::<Vec<Object>>()?),
        ])
    }

    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("min", m.encode_value(&self.min)?),
            ("max", m.encode_value(&self.max)?),
            // Go marshals a nil slice as an empty array.
            (
                "objects",
                m.encode_value(self.objects.as_deref().unwrap_or(&[]))?,
            ),
        ])
    }

    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "Partition",
            scope: PKG,
        })
    }
}

fn sup(v: &Value) -> String {
    superdb::sup::format_value(v)
}

/// A type's scope and name as errors give them.
fn display((scope, name): (&str, &str)) -> String {
    if scope.is_empty() {
        return name.to_string();
    }
    format!("{scope}.{name}")
}

/// The fields of a record value of a named type, for unmarshaling the
/// db's metadata as Go's unmarshaler does (by field name, ignoring fields
/// it doesn't know and leaving absent ones zero).
pub(crate) struct Fields<'a> {
    /// The scope and name of the record's type, for errors.
    name: (&'a str, &'a str),
    fields: &'a [(String, Value)],
}

impl<'a> Fields<'a> {
    /// The fields of `v`, a record whose named type, if any, must be
    /// `name`.
    pub(crate) fn of(v: &'a Value, name: (&'a str, &'a str)) -> Result<Fields<'a>> {
        let mut v = v;
        loop {
            v = match v {
                Value::Named(n, inner) => {
                    if (n.scope(), n.name()) != name {
                        return Err(Error::other(format!(
                            "cannot unmarshal value of type {n} into {}",
                            display(name)
                        )));
                    }
                    inner
                }
                Value::Union(_, inner) => inner,
                Value::Record(fields) => return Ok(Fields { name, fields }),
                _ => {
                    return Err(Error::other(format!(
                        "cannot unmarshal non-record value into {}",
                        display(name)
                    )));
                }
            }
        }
    }

    /// The value of field `name`, with any union around it removed.
    pub(crate) fn get(&self, name: &str) -> Option<&'a Value> {
        let mut v = self
            .fields
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v)?;
        while let Value::Union(_, inner) = v {
            v = inner;
        }
        Some(v)
    }

    pub(crate) fn bad(&self, field: &str) -> Error {
        Error::other(format!(
            "cannot unmarshal field \"{field}\" of {}: incompatible type",
            display(self.name)
        ))
    }

    pub(crate) fn uuid(&self, name: &str) -> Result<Uuid> {
        match self.get(name) {
            Some(Value::Uuid(b)) => Ok(Uuid(*b)),
            None | Some(Value::Null) => Ok(Uuid::default()),
            Some(_) => Err(self.bad(name)),
        }
    }

    pub(crate) fn string(&self, name: &str) -> Result<String> {
        match self.get(name) {
            Some(Value::String(s)) => Ok(s.clone()),
            None | Some(Value::Null) => Ok(String::new()),
            Some(_) => Err(self.bad(name)),
        }
    }

    /// A `super(all)` field, as Go unmarshals it into a `super.Value`: the
    /// value in it, of its actual type.  An absent field is null.
    pub(crate) fn super_value(&self, name: &str) -> Result<Value> {
        match self.get(name) {
            Some(Value::Super(_, inner, _)) => Ok((**inner).clone()),
            None => Ok(Value::Null),
            Some(_) => Err(Error::other("super value is not type super(all)")),
        }
    }

    pub(crate) fn record(&self, name: &str) -> Option<&'a Value> {
        self.get(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use superdb::marshal::TypeStyle;

    fn object(id: u8, min: Value, max: Value) -> Object {
        let mut o = Object::new();
        o.id = Uuid([id; 16]);
        o.min = min;
        o.max = max;
        o
    }

    #[test]
    fn display() {
        let mut o = object(1, Value::Int64(1), Value::Int64(2));
        o.count = 1;
        o.size = 87;
        assert_eq!(
            o.to_string(),
            "01010101-0101-0101-0101-010101010101 1 value in 87 data bytes"
        );
        o.count = 2;
        assert!(o.to_string().ends_with(" 2 values in 87 data bytes"));
    }

    #[test]
    fn new_object() {
        let (a, b) = (Object::new(), Object::new());
        assert!(!a.is_zero() && a != b);
        assert!(Object::default().is_zero());
        assert!(matches!(a.min, Value::Missing));
        // UUIDv7s order by time.
        assert!(a.id < b.id);
    }

    #[test]
    fn uris() {
        let path = Uri::parse("/lake/t/data").unwrap();
        let o = object(0xab, Value::Null, Value::Null);
        let id = o.id.to_string();
        assert_eq!(o.uri(&path).to_string(), format!("/lake/t/data/{id}.bsup"));
        assert_eq!(
            o.object_prefix(&path).to_string(),
            format!("/lake/t/data/{id}")
        );
    }

    #[test]
    fn marshal_round_trip() {
        let sctx = Context::new();
        let mut o = object(7, Value::Int64(1), Value::String("z".into()));
        o.typ = Some(
            sctx.lookup_type_record(vec![superdb::Field::new("a", Type::INT64)])
                .unwrap(),
        );
        o.count = 3;
        o.size = 99;
        let mut m = Marshaler::new(&sctx);
        m.decorate(TypeStyle::Scoped);
        let v = m.marshal(&o).unwrap();
        let text = superdb::sup::format_value(&v);
        let want = "{id:07070707-0707-0707-0707-070707070707,type:<{a:int64}>,min:1::any,max:\"z\"::any,count:3,size:99}::superdb.ai/db/data.Object@h";
        assert!(text.starts_with(want), "{text}");
        let back = Object::from_value(&v).unwrap();
        assert_eq!(
            superdb::sup::format_value(&m.marshal(&back).unwrap()),
            superdb::sup::format_value(&v)
        );
        // An object with no type and missing bounds.  Its record type has
        // `type:null`, so it can't be named data.Object in the same
        // context as a typed object.
        let o = Object::new();
        let sctx = Context::new();
        let mut m = Marshaler::new(&sctx);
        m.decorate(TypeStyle::Scoped);
        let v = m.marshal(&o).unwrap();
        let back = Object::from_value(&v).unwrap();
        assert!(back.typ.is_none() && matches!(back.min, Value::Missing));
    }

    #[test]
    fn fused() {
        let sctx = Context::new();
        let ta = sctx
            .lookup_type_record(vec![superdb::Field::new("a", Type::INT64)])
            .unwrap();
        let tb = sctx
            .lookup_type_record(vec![superdb::Field::new("b", Type::STRING)])
            .unwrap();
        let mut a = object(1, Value::Null, Value::Null);
        a.typ = Some(ta);
        let mut b = object(2, Value::Null, Value::Null);
        b.typ = Some(tb);
        let out = Context::new();
        let t = fused_type(&out, &[&a, &b, &a]).unwrap().unwrap();
        assert_eq!(
            superdb::sup::format_type(&t),
            "{a:super(int64|missing),b:super(string|missing)}"
        );
        assert!(fused_type(&out, &[]).unwrap().is_none());
        let c = object(3, Value::Null, Value::Null);
        assert!(fused_type(&out, &[&a, &c]).unwrap().is_none());
    }

    #[test]
    fn sort() {
        let i = Value::Int64;
        let objs = vec![
            object(1, i(5), i(9)),
            object(2, i(1), i(4)),
            object(3, i(1), i(2)),
            object(4, i(5), i(9)),
            object(5, Value::Null, Value::Null),
        ];
        let ids = |v: &[Object]| v.iter().map(|o| o.id.0[0]).collect::<Vec<_>>();
        let mut asc = objs.clone();
        sort_objects(&mut asc, Which::Asc);
        // Equal spans keep their order; nulls are last ascending and,
        // as in Go, first descending.
        assert_eq!(ids(&asc), [3, 2, 1, 4, 5]);
        let mut desc = objs.clone();
        sort_objects(&mut desc, Which::Desc);
        assert_eq!(ids(&desc), [5, 1, 4, 2, 3]);
    }

    #[test]
    fn partition() {
        let i = Value::Int64;
        let p = Partition {
            min: i(1),
            max: i(9),
            objects: Some(vec![object(1, i(2), i(3))]),
        };
        assert_eq!(p.format_range(), "[1-9]");
        assert_eq!(p.format_range_of(0), "[1-9,2-3]");
        assert!(!p.is_zero() && Partition::default().is_zero());
        // Go marshals a nil slice as an empty array.
        let sctx = Context::new();
        let mut m = Marshaler::new(&sctx);
        m.decorate(TypeStyle::Scoped);
        let v = m.marshal(&Partition::default()).unwrap();
        let text = superdb::sup::format_value(&v);
        let want = "{min:null::any,max:null::any,objects:[]}::superdb.ai/db/data.Partition@h";
        assert!(text.starts_with(want), "{text}");
    }
}
