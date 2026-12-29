//! Casting to string (Go's `runtime/expr/cast/string.go`).

use superdb::{Primitive, Value};
use superdb_vector::types::{TypeView, view};
use superdb_vector::{Any, BytesTable, StringVec, pick, reverse_pick, to_value};

use super::number::to_float16;
use super::{Res, length_of, slot, strconv};
use crate::context::Context;

/// Go's `castToString`.
pub fn cast_to_string(_rctx: &Context, vec: &Any, index: Option<&[u32]>) -> Res {
    let n = length_of(vec, index);
    let mut bytes: Vec<u8> = Vec::new();
    let mut offs = vec![0u32];
    let mut each = |f: &mut dyn FnMut(u32, &mut Vec<u8>)| {
        for i in 0..n {
            f(slot(index, i), &mut bytes);
            offs.push(bytes.len() as u32);
        }
    };
    match vec {
        Any::Int(v) => {
            if v.typ == superdb::Type::DURATION {
                each(&mut |idx, b| {
                    b.extend_from_slice(format_duration(v.values[idx as usize]).as_bytes())
                });
            } else if v.typ == superdb::Type::TIMESTAMP {
                each(&mut |idx, b| {
                    b.extend_from_slice(format_time(v.values[idx as usize]).as_bytes())
                });
            } else {
                each(&mut |idx, b| {
                    b.extend_from_slice(v.values[idx as usize].to_string().as_bytes())
                });
            }
        }
        Any::Uint(v) => {
            each(&mut |idx, b| b.extend_from_slice(v.values[idx as usize].to_string().as_bytes()))
        }
        Any::Float(v) => {
            let p = match view(&v.typ) {
                TypeView::Primitive(p) => p,
                _ => Primitive::Float64,
            };
            each(&mut |idx, b| {
                let mut x = v.values[idx as usize];
                let single = match p {
                    // Discard extra precision.
                    Primitive::Float16 => {
                        x = to_float16(x);
                        true
                    }
                    Primitive::Float32 => true,
                    _ => false,
                };
                b.extend_from_slice(strconv::format_float(x, single).as_bytes());
            })
        }
        Any::String(v) => {
            let Some(index) = index else {
                return Res::ok(vec.clone());
            };
            for &idx in index {
                bytes.extend_from_slice(v.table().bytes(idx));
                offs.push(bytes.len() as u32);
            }
        }
        Any::Bytes(v) => {
            let errs: Vec<u32> = (0..n)
                .filter(|&i| std::str::from_utf8(v.value(slot(index, i))).is_err())
                .collect();
            const ERR_MSG: &str = "invalid UTF-8";
            if errs.len() == n as usize {
                return Res {
                    msg: ERR_MSG,
                    ..Res::fail()
                };
            }
            let mut out: Any = StringVec::new(v.table().clone()).into();
            if let Some(index) = index {
                out = pick(&out, index);
            }
            if !errs.is_empty() {
                out = reverse_pick(&out, &errs);
            }
            return Res {
                msg: ERR_MSG,
                ..Res::with_errs(out, errs)
            };
        }
        Any::Uuid(v) => each(&mut |idx, b| {
            let mut buf = uuid::Uuid::encode_buffer();
            let u = uuid::Uuid::from_bytes(v.values[idx as usize]);
            b.extend_from_slice(u.hyphenated().encode_lower(&mut buf).as_bytes())
        }),
        Any::Ip(v) => each(&mut |idx, b| {
            let s = match v.values[idx as usize] {
                Some(ip) => superdb::sup::format_value(&Value::Ip(ip)),
                // Go's zero netip.Addr.
                None => "invalid IP".into(),
            };
            b.extend_from_slice(s.as_bytes())
        }),
        Any::Net(v) => each(&mut |idx, b| {
            let (ip, bits) = v.values[idx as usize];
            b.extend_from_slice(superdb::sup::format_value(&Value::Net(ip, bits)).as_bytes())
        }),
        Any::Enum(v) => {
            let TypeView::Enum(symbols) = view(&v.typ) else {
                return Res::fail();
            };
            let mut errs = Vec::new();
            for i in 0..n {
                let val = v.uint.values[slot(index, i) as usize];
                match usize::try_from(val).ok().and_then(|k| symbols.get(k)) {
                    Some(sym) => {
                        bytes.extend_from_slice(sym.as_bytes());
                        offs.push(bytes.len() as u32);
                    }
                    None => errs.push(i),
                }
            }
            return Res::with_errs(StringVec::new(BytesTable::new(offs, bytes)).into(), errs);
        }
        _ => {
            let mut errs = Vec::new();
            for i in 0..n {
                match to_value(vec, slot(index, i)) {
                    Ok(v) => {
                        bytes.extend_from_slice(superdb::sup::format_value(&v).as_bytes());
                        offs.push(bytes.len() as u32);
                    }
                    Err(_) => errs.push(i),
                }
            }
            return Res::with_errs(StringVec::new(BytesTable::new(offs, bytes)).into(), errs);
        }
    }
    Res::ok(StringVec::new(BytesTable::new(offs, bytes)).into())
}

/// Go's `nano.Ts(v).Time().Format(time.RFC3339Nano)`.
fn format_time(v: i64) -> String {
    superdb::sup::format_value(&Value::Timestamp(v))
}

/// Go's `nano.Duration(v).String()`.
fn format_duration(v: i64) -> String {
    superdb::sup::format_value(&Value::Duration(v))
}
