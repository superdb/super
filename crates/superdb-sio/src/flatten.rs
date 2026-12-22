//! Flattening nested records (Go's `runtime/sam/expr/flattener.go`), for
//! the formats that write flat rows (CSV, TSV and Zeek).

use std::collections::HashSet;

use superdb::Value;

use crate::Error;
use crate::util::go_quote;

/// Fails, as Go's record type lookup does, if two flattened fields have
/// the same name (e.g., `{"a.b":1,a:{b:2}}`).  Go panics.
pub fn check_unique(fields: &[(String, Value)]) -> Result<(), Error> {
    let mut seen = HashSet::new();
    for (name, _) in fields {
        if !seen.insert(name.as_str()) {
            return Err(Error::new(format!(
                "duplicate field: {}",
                go_quote(name.as_bytes())
            )));
        }
    }
    Ok(())
}

/// Go's `Flattener.Flatten`: the fields of record `rec` with each field
/// whose value is a record (looking through named types, as Go's
/// `TypeUnder` does) replaced by its own flattened fields, named
/// `outer.inner`.  Returns `None` if `rec` isn't a record.
pub fn flatten(rec: &Value) -> Option<Vec<(String, Value)>> {
    let Value::Record(fields) = under_named(rec) else {
        return None;
    };
    let mut out = Vec::with_capacity(fields.len());
    flatten_into(&mut out, "", fields);
    Some(out)
}

fn flatten_into(out: &mut Vec<(String, Value)>, prefix: &str, fields: &[(String, Value)]) {
    stacker::maybe_grow(64 * 1024, 2 << 20, || flatten_fields(out, prefix, fields))
}

fn flatten_fields(out: &mut Vec<(String, Value)>, prefix: &str, fields: &[(String, Value)]) {
    for (name, v) in fields {
        let name = format!("{prefix}{name}");
        match under_named(v) {
            Value::Record(inner) => flatten_into(out, &format!("{name}."), inner),
            _ => out.push((name, v.clone())),
        }
    }
}

/// The value inside named and ref values (whose types `TypeUnder`
/// looks through).
pub fn under_named(v: &Value) -> &Value {
    let mut v = v;
    while let Value::Named(_, x) | Value::Ref(_, x) = v {
        v = x;
    }
    v
}
