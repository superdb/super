//! Formatting vectors for debugging.
//!
//! Go source: `vector/debug.go`.

use std::fmt::{self, Write};

use crate::Any;
use crate::scode::Builder;

/// Go's `FormatValues`: the SUP of the values of `vec`, separated by commas.
pub fn format_values(vec: &Any) -> String {
    match crate::to_values(vec) {
        Ok(vals) => vals
            .iter()
            .map(superdb::sup::format_value)
            .collect::<Vec<_>>()
            .join(", "),
        Err(err) => format!("<{err}>"),
    }
}

/// Go's `PrintSlot`: prints the SUP of the value at `slot`.
pub fn print_slot(vec: &Any, slot: u32) {
    let mut b = Builder::new();
    let (typ, body) = crate::value_at(&mut b, vec, slot);
    match crate::types::decode_value(&typ, body) {
        Ok(v) => println!("{}", superdb::sup::format_value(&v)),
        Err(err) => println!("<{err}>"),
    }
}

/// Go's `Format`: the structure of `vec`, one vector per line.
pub fn format(vec: &Any) -> String {
    let mut s = String::new();
    write(&mut s, Some(vec), "", "");
    s
}

impl fmt::Debug for Any {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&format(self))
    }
}

/// Formats a slice as Go's `%v` does (e.g., `[1 2 3]`).
fn slice<T: fmt::Display>(s: &[T]) -> String {
    let items: Vec<String> = s.iter().map(ToString::to_string).collect();
    format!("[{}]", items.join(" "))
}

fn write(w: &mut String, vec: Option<&Any>, indent: &str, prefix: &str) {
    crate::stack::grow(|| write_here(w, vec, indent, prefix))
}

fn write_here(w: &mut String, vec: Option<&Any>, indent: &str, _prefix: &str) {
    let Some(vec) = vec else {
        w.push_str("<nil>");
        return;
    };
    if let Any::Labeled(l) = vec {
        w.push_str("Labeled ");
        w.push_str(&l.label);
        write(w, l.any.as_ref(), &format!("{indent}   "), "");
        return;
    }
    let typ = match vec {
        Any::Dynamic(_) => String::new(),
        _ => format!(" type={}", vec.typ()),
    };
    // Go formats the prefix as empty.
    let _ = write!(w, "{indent}{}{typ} len={}", vec.go_type(), vec.len());
    let indent = &format!("{indent}   ");
    match vec {
        Any::Uint(v) => {
            let _ = write!(w, " values={}", slice(&v.values));
        }
        Any::Int(v) => {
            let _ = write!(w, " values={}", slice(&v.values));
        }
        Any::Float(v) => {
            let _ = write!(w, " values={}", slice(&v.values));
        }
        Any::Bool(v) => {
            let _ = write!(w, " bits={}", v.bits);
        }
        Any::Bytes(v) => {
            let (offs, bytes) = v.table.slices();
            let _ = write!(w, " offs={} bytes={}", slice(offs), slice(bytes));
        }
        Any::String(v) => {
            let (offs, bytes) = v.table.slices();
            let _ = write!(
                w,
                " offsets={} bytes={}",
                slice(offs),
                String::from_utf8_lossy(bytes)
            );
        }
        Any::Ip(v) => {
            // Go prints its zero netip.Addr as "invalid IP".
            let ips: Vec<String> = v
                .values
                .iter()
                .map(|a| a.map_or("invalid IP".to_string(), |a| a.to_string()))
                .collect();
            let _ = write!(w, " values={}", slice(&ips));
        }
        Any::Uuid(v) => {
            let vals: Vec<String> = v.values.iter().map(|u| format!("{u:02x?}")).collect();
            let _ = write!(w, " values={}", slice(&vals));
        }
        Any::Net(v) => {
            let vals: Vec<String> = v.values.iter().map(|(a, b)| format!("{a}/{b}")).collect();
            let _ = write!(w, " values={}", slice(&vals));
        }
        Any::TypeValue(_)
        | Any::Null(_)
        | Any::Missing(_)
        | Any::None(_)
        | Any::Empty(_)
        | Any::TypeOnly(_) => {}
        Any::Record(v) => {
            for (k, f) in v.fields.iter().enumerate() {
                w.push('\n');
                write(w, Some(f), indent, &format!("fields[{k}]="));
            }
        }
        Any::Array(v) => {
            let _ = writeln!(w, " offsets={}", slice(&v.offsets));
            write(w, Some(&v.values), indent, "values=");
        }
        Any::Set(v) => {
            let _ = writeln!(w, " offsets={}", slice(&v.offsets));
            write(w, Some(&v.values), indent, "values=");
        }
        Any::Map(v) => {
            let _ = writeln!(w, " offsets={}", slice(&v.offsets));
            write(w, Some(&v.keys), indent, "keys=");
            w.push('\n');
            write(w, Some(&v.values), indent, "values=");
        }
        Any::Union(v) => {
            let _ = write!(w, " tags={}", slice(v.tags()));
            for (k, val) in v.values().iter().enumerate() {
                w.push('\n');
                write(w, Some(val), indent, &format!("values[{k}]="));
            }
        }
        Any::Error(v) => {
            w.push('\n');
            write(w, Some(&v.vals), indent, "vals=");
        }
        Any::Enum(v) => {
            let _ = write!(
                w,
                "\n{indent}Uint type={} len={} values={}",
                v.uint.typ,
                v.uint.len(),
                slice(&v.uint.values)
            );
        }
        Any::Named(v) => {
            w.push('\n');
            write(w, Some(&v.any), indent, " any=");
        }
        Any::Const(v) => {
            w.push('\n');
            write(w, Some(&v.any), indent, "any=");
        }
        Any::Dict(v) => {
            let _ = writeln!(w, " index={}", slice(&v.index));
            write(w, Some(&v.any), indent, "any=");
        }
        Any::Dynamic(v) => {
            let _ = write!(w, " tags={}", slice(&v.tags));
            for (k, val) in v.values.iter().enumerate() {
                w.push('\n');
                write(w, Some(val), indent, &format!("values[{k}]="));
            }
        }
        Any::Super(v) => {
            let _ = writeln!(w, " subtype=?");
            write(w, Some(&v.values), indent, "values=");
        }
        Any::Option(v) => {
            let style = match v.any {
                Any::None(_) => "none",
                Any::Dynamic(_) => "both",
                _ => "some",
            };
            let _ = writeln!(w, " style={style}");
            write(w, Some(&v.any), indent, "any=");
        }
        Any::View(v) => {
            let _ = writeln!(w, " index={}", slice(&v.index));
            write(w, Some(&v.any), indent, "any=");
        }
        Any::NoRip(_) | Any::Control(_) | Any::Labeled(_) => {
            let _ = write!(w, " unknown {}", vec.go_type());
        }
    }
}
