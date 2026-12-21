//! The HTTP options of `from` (Go's `runtime/exec/http.go`): the method,
//! headers and body of a request, from the values of their expressions.
//! The compiler checks constant options with them, and the runtime reads
//! the options of each request.

use std::collections::BTreeMap;

use superdb::Value;

/// Go's `Value.Under`: `v` without named, union and super wrappers.
fn under(v: &Value) -> &Value {
    match v {
        Value::Named(_, v) | Value::Union(_, v) | Value::Super(_, v, _) => under(v),
        v => v,
    }
}

/// Go's `present`: `v` without wrappers, or `None` if it's absent (null,
/// missing or none).
fn present(v: &Value) -> Option<&Value> {
    match under(v) {
        Value::Option(_, None) | Value::Null | Value::Missing | Value::None => None,
        Value::Option(_, Some(v)) => present(v),
        v => Some(v),
    }
}

/// Go's `exec.HTTPMethod`: the method `val` names, or "" (GET) if it's
/// absent.
pub fn http_method(val: &Value) -> Result<String, String> {
    match present(val) {
        None => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err("method value must be a string".into()),
    }
}

/// Go's `exec.HTTPBody`: the body `val` holds, a string or bytes, or
/// `None` if it's absent.
pub fn http_body(val: &Value) -> Result<Option<Vec<u8>>, String> {
    match present(val) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_bytes().to_vec())),
        Some(Value::Bytes(b)) => Ok(Some(b.clone())),
        Some(_) => Err("body value must be a string or bytes".into()),
    }
}

/// The headers of a request, by name as given (Go's `http.Header` map,
/// which Go sends with its keys as they are).
pub type Headers = BTreeMap<String, Vec<String>>;

/// Go's `exec.HTTPHeaders`: the headers `val` gives, a record whose
/// fields are each a string or an array or set of strings, or `None` if
/// it's absent.  Absent fields and elements are ignored.
pub fn http_headers(val: &Value) -> Result<Option<Headers>, String> {
    let Some(v) = present(val) else {
        return Ok(None);
    };
    let Value::Record(fields) = v else {
        return Err("headers value must be a record".into());
    };
    let mut headers = Headers::new();
    for (name, fv) in fields {
        let Some(fv) = present(fv) else {
            continue;
        };
        let strings = match fv {
            Value::Array(_, elems) | Value::Set(_, elems) => {
                let mut out = Vec::new();
                for e in elems {
                    match present(e) {
                        None => continue,
                        Some(Value::String(s)) => out.push(s.clone()),
                        Some(_) => {
                            return Err("array elements of header field must be strings".into());
                        }
                    }
                }
                out
            }
            Value::String(s) => vec![s.clone()],
            _ => {
                return Err(
                    "header field value must be a string or an array or set of strings".into(),
                );
            }
        };
        headers.entry(name.clone()).or_default().extend(strings);
    }
    Ok(Some(headers))
}
