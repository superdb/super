//! `date_part` (Go's `runtime/expr/function` `datepart.go`, the
//! generated `datepartfuncs.go`, and, for a part that isn't a constant,
//! the sam package's `DatePart` in `runtime/sam/expr/function/datepart.go`).

use std::sync::Arc;

use superdb_vector::scode::Builder;
use superdb_vector::types::{Field, Type};
use superdb_vector::{
    Any, Const, Dict, DynamicValueBuilder, Error as ErrorVec, Int, int_value, string_value, under,
};

use super::gotime::Time;
use crate::context::Context;
use crate::expr::function::Function;
use crate::expr::{CATCH_ALL, catch_first};

/// Go's `DatePart`.
pub struct DatePart {
    rctx: Arc<Context>,
}

impl DatePart {
    pub(super) fn new(rctx: &Arc<Context>) -> DatePart {
        DatePart { rctx: rctx.clone() }
    }

    /// Go's `slow`, which calls the sam package's `DatePart` on each
    /// part and time.
    fn slow(&self, part_arg: &Any, time_arg: &Any) -> Any {
        let sctx = &self.rctx.sctx;
        let mut b = DynamicValueBuilder::new();
        for i in 0..part_arg.len() {
            let part = string_value(part_arg, i);
            match lookup_date_part(&go_to_lower(&part)) {
                Some(f) => {
                    let v = f(&Time::from_ts(int_value(time_arg, i)));
                    b.write(&Type::INT64, &superdb_vector::scode::encode_int(v));
                }
                None => {
                    // sctx.WrapError("date_part: unknown part name", part)
                    let rec = sctx.must_lookup_type_record(vec![
                        Field::new("message", Type::STRING),
                        Field::new("on", Type::STRING),
                    ]);
                    let mut body = Builder::new();
                    body.append(b"date_part: unknown part name");
                    body.append(part.as_bytes());
                    b.write(&sctx.lookup_type_error(&rec), body.bytes());
                }
            }
        }
        b.build(sctx)
    }
}

impl Function for DatePart {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "date_part") {
            return vec;
        }
        if args[0].typ().id() != Type::STRING.id() {
            let msg = "date_part: string value required for part argument";
            return ErrorVec::new_wrapped(sctx, msg, &args[0]).into();
        }
        if args[1].typ().id() != Type::TIMESTAMP.id() {
            let msg = "date_part: timestamp value required for time argument";
            return ErrorVec::new_wrapped(sctx, msg, &args[1]).into();
        }
        let (part_arg, time_arg) = (under(&args[0]), under(&args[1]));
        if !matches!(part_arg, Any::Const(_)) {
            return self.slow(part_arg, time_arg);
        }
        let Some(f) = lookup_date_part(&go_to_lower(&string_value(part_arg, 0))) else {
            return ErrorVec::new_wrapped(sctx, "date_part: unknown part name", &args[0]).into();
        };
        date_part(time_arg, f)
    }
}

/// The part of a time that a part name gives (Go's `datePartFuncs` and
/// the sam package's `lookupDatePartEval`, which agree).
type PartFn = fn(&Time) -> i64;

fn lookup_date_part(part: &str) -> Option<PartFn> {
    Some(match part {
        "day" => |t| i64::from(t.day),
        "dow" | "dayofweek" => |t| i64::from(t.weekday),
        "hour" => |t| i64::from(t.hour),
        "microseconds" => |t| i64::from(t.second) * 1_000_000 + i64::from(t.nanosecond / 1_000),
        "milliseconds" => |t| i64::from(t.second) * 1_000 + i64::from(t.nanosecond / 1_000_000),
        "minute" => |t| i64::from(t.minute),
        "month" => |t| i64::from(t.month),
        "second" => |t| i64::from(t.second),
        "year" => |t| t.year,
        _ => return None,
    })
}

/// A generated `date_time_*` function of Go's `datepartfuncs.go`: the
/// part `f` of each time of `vec` as an int64.
fn date_part(vec: &Any, f: PartFn) -> Any {
    let part = |i| f(&Time::from_ts(int_value(vec, i)));
    match vec {
        Any::Const(_) => Const::new_int(Type::INT64, part(0), vec.len()).into(),
        Any::Dict(d) => Dict::new(date_part(&d.any, f), d.index.clone(), d.counts.clone()).into(),
        _ => Int::new(Type::INT64, (0..vec.len()).map(part).collect()).into(),
    }
}

/// Go's `strings.ToLower`, which maps each rune with `unicode.ToLower`,
/// so a rune whose lower case is more than one rune (only U+0130, whose
/// lower case Go takes to be `i`) maps to the first.
fn go_to_lower(s: &str) -> String {
    s.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;

    #[test]
    fn date_part() {
        let r = rctx();
        let ts = vec_of(
            &r,
            &["2020-03-04T05:06:07.123456789Z", "1969-12-31T23:59:59.5Z"],
        );
        let call_part = |p: &str| call(&r, "date_part", vec![const_of(&r, p, 2), ts.clone()]);
        assert_eq!(call_part("\"Year\""), ["2020", "1969"]);
        assert_eq!(call_part("\"month\""), ["3", "12"]);
        assert_eq!(call_part("\"day\""), ["4", "31"]);
        assert_eq!(call_part("\"DOW\""), ["3", "3"]);
        assert_eq!(call_part("\"dayofweek\""), ["3", "3"]);
        assert_eq!(call_part("\"hour\""), ["5", "23"]);
        assert_eq!(call_part("\"minute\""), ["6", "59"]);
        assert_eq!(call_part("\"second\""), ["7", "59"]);
        assert_eq!(call_part("\"milliseconds\""), ["7123", "59500"]);
        assert_eq!(call_part("\"microseconds\""), ["7123456", "59500000"]);
        // Go lowercases U+0130 to i.
        assert_eq!(call_part("\"m\u{130}nute\""), ["6", "59"]);
        assert_eq!(
            call_part("\"x\""),
            [
                "error({message:\"date_part: unknown part name\",on:\"x\"})",
                "error({message:\"date_part: unknown part name\",on:\"x\"})"
            ]
        );
        let parts = vec_of(&r, &["\"hour\"", "\"nope\""]);
        assert_eq!(
            call(&r, "date_part", vec![parts, ts.clone()]),
            [
                "5",
                "error({message:\"date_part: unknown part name\",on:\"nope\"})"
            ]
        );
        assert_eq!(
            call(&r, "date_part", vec![const_of(&r, "1", 2), ts])[0],
            "error({message:\"date_part: string value required for part argument\",on:1})"
        );
    }
}
