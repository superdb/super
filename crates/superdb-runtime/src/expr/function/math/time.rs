//! Time functions (Go's `runtime/expr/function` `time.go`).

use std::sync::Arc;
#[cfg_attr(
    all(target_family = "wasm", target_os = "unknown"),
    allow(unused_imports)
)]
use std::time::{SystemTime, UNIX_EPOCH};

use superdb_vector::types::Type;
use superdb_vector::{
    APPLY_NONE, Any, Const, Dict, Error as ErrorVec, Int, StringVec, combine, flatten_view,
    int_value, pick, string_value, under,
};

use super::gotime::Time;
use super::strftime::Strftime as Format;
use crate::context::Context;
use crate::expr::function::{Function, under_all};
use crate::expr::{CATCH_ALL, apply_all, catch_first};

/// Go's `Bucket`.
pub struct Bucket {
    rctx: Arc<Context>,
    name: String,
}

impl Bucket {
    pub(super) fn new(rctx: &Arc<Context>, name: &str) -> Bucket {
        Bucket {
            rctx: rctx.clone(),
            name: name.to_string(),
        }
    }

    fn call_one(&self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "bucket") {
            return vec;
        }
        let (ts, bin) = (&args[0], &args[1]);
        if let Any::Const(_) = bin {
            return const_bin(ts, int_value(bin, 0));
        }
        let ints = (0..ts.len())
            .map(|i| {
                let dur = int_value(ts, i);
                match int_value(bin, i) {
                    0 => dur,
                    bin => trunc(dur, bin),
                }
            })
            .collect();
        Int::new(result_type(ts), ints).into()
    }
}

impl Function for Bucket {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "bucket") {
            return vec;
        }
        let args = under_all(args);
        let (ts, bin) = (&args[0], &args[1]);
        let (ts_id, bin_id) = (ts.typ().id(), bin.typ().id());
        if ts_id != Type::DURATION.id() && ts_id != Type::TIMESTAMP.id() {
            let msg = format!(
                "{}: first argument is not a timestamp or duration",
                self.name
            );
            return ErrorVec::new_wrapped(sctx, &msg, ts).into();
        }
        if bin_id != Type::DURATION.id() {
            let msg = format!("{}: second argument is not a duration", self.name);
            return ErrorVec::new_wrapped(sctx, &msg, bin).into();
        }
        apply_all(APPLY_NONE, |vecs| self.call_one(vecs), args)
    }
}

/// Go's `constBin`.
fn const_bin(ts: &Any, bin: i64) -> Any {
    if bin == 0 {
        // Go casts ts to its own type.
        return ts.clone();
    }
    match under(ts) {
        Any::Const(c) => Const::new(const_bin(&c.any, bin), ts.len()).into(),
        Any::View(v) => match flatten_view(v) {
            Some(flat) => const_bin(&flat, bin),
            None => pick(&const_bin(&v.any, bin), &v.index),
        },
        Any::Dict(d) => Dict::new(const_bin(&d.any, bin), d.index.clone(), d.counts.clone()).into(),
        Any::Int(v) => {
            let ints = v.values.iter().map(|&x| trunc(x, bin)).collect();
            Int::new(v.typ.clone(), ints).into()
        }
        // E.g., the values of an empty array.
        vec if vec.is_empty() => vec.clone(),
        vec => panic!("bucket of {}", vec.go_type()),
    }
}

/// Go's `resultType`.
fn result_type(ts: &Any) -> Type {
    if ts.typ().id() == Type::DURATION.id() {
        Type::DURATION
    } else {
        Type::TIMESTAMP
    }
}

/// Go's `nano.Duration.Trunc` (and `nano.Ts.Trunc`) for a nonzero `bin`,
/// with Go's wrapping arithmetic.
fn trunc(d: i64, bin: i64) -> i64 {
    let mut r = d.wrapping_rem(bin);
    if r < 0 {
        r = r.wrapping_add(bin.max(bin.wrapping_neg()));
        if d < i64::MIN.wrapping_add(r) {
            return i64::MIN;
        }
    }
    d.wrapping_sub(r)
}

/// Go's `Now`.
pub struct Now;

impl Function for Now {
    fn call(&mut self, args: &[Any]) -> Any {
        // std can't tell the time in a browser: JavaScript's clock, in
        // milliseconds.
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        let now = (js_sys::Date::now() * 1e6) as i64;
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        let now = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
            Err(e) => i64::try_from(e.duration().as_nanos()).map_or(i64::MIN, |n| -n),
        };
        Const::new_int(Type::TIMESTAMP, now, args[0].len()).into()
    }

    fn needs_input(&self) -> bool {
        true
    }
}

/// Go's `Strftime`.
pub struct Strftime {
    rctx: Arc<Context>,
}

impl Strftime {
    pub(super) fn new(rctx: &Arc<Context>) -> Strftime {
        Strftime { rctx: rctx.clone() }
    }

    fn fast_path(&self, fvec: &Any, tvec: &Any) -> Any {
        let format = string_value(fvec, 0);
        let f = match Format::new(&format) {
            Ok(f) => f,
            Err(err) => {
                let msg = format!("strftime: {err}");
                return ErrorVec::new_wrapped(&self.rctx.sctx, &msg, fvec).into();
            }
        };
        match tvec {
            Any::Const(_) => {
                let s = f.format(&Time::from_ts(int_value(tvec, 0)));
                Const::new_string(&s, tvec.len()).into()
            }
            Any::Dict(d) => {
                Dict::new(format_all(&f, &d.any), d.index.clone(), d.counts.clone()).into()
            }
            _ => format_all(&f, tvec),
        }
    }

    fn slow_path(&self, fvec: &Any, tvec: &Any) -> Any {
        let mut f: Option<Format> = None;
        let mut err_index = Vec::new();
        let mut err_msgs = StringVec::new_empty(0);
        let mut out = StringVec::new_empty(0);
        for i in 0..fvec.len() {
            let format = string_value(fvec, i);
            if f.as_ref().is_none_or(|f| f.pattern() != format) {
                match Format::new(&format) {
                    Ok(new) => f = Some(new),
                    Err(err) => {
                        err_index.push(i);
                        err_msgs.append(&format!("strftime: {err}"));
                        continue;
                    }
                }
            }
            let t = Time::from_ts(int_value(tvec, i));
            out.append(&f.as_ref().expect("compiled").format(&t));
        }
        let out: Any = out.into();
        if !err_index.is_empty() {
            let err =
                ErrorVec::new_vec_wrapped(&self.rctx.sctx, err_msgs.into(), pick(fvec, &err_index));
            return combine(&out, &err_index, err.into());
        }
        out
    }
}

/// Go's `fastPathLoop`: the times of `vec` formatted.
fn format_all(f: &Format, vec: &Any) -> Any {
    let mut out = StringVec::new_empty(vec.len());
    for i in 0..vec.len() {
        out.append(&f.format(&Time::from_ts(int_value(vec, i))));
    }
    out.into()
}

impl Function for Strftime {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "strftime") {
            return vec;
        }
        let args = under_all(args);
        let (fvec, tvec) = (&args[0], &args[1]);
        if fvec.typ().id() != Type::STRING.id() {
            let msg = "strftime: string value required for format arg";
            return ErrorVec::new_wrapped(sctx, msg, fvec).into();
        }
        if tvec.typ().id() != Type::TIMESTAMP.id() {
            let msg = "strftime: timestamp value required for time arg";
            return ErrorVec::new_wrapped(sctx, msg, tvec).into();
        }
        if let Any::Const(_) = fvec {
            return self.fast_path(fvec, tvec);
        }
        self.slow_path(fvec, tvec)
    }
}

#[cfg(test)]
mod tests {
    use superdb_vector::{Empty, Named, View};

    use super::super::testing::*;
    use super::*;

    #[test]
    fn trunc_wraps() {
        assert_eq!(trunc(7, 5), 5);
        assert_eq!(trunc(-7, 5), -10);
        assert_eq!(trunc(-7, -5), -10);
        assert_eq!(trunc(i64::MIN, -1), i64::MIN);
        assert_eq!(trunc(-1, i64::MIN), i64::MIN);
        assert_eq!(trunc(i64::MIN + 1, 10), i64::MIN);
    }

    #[test]
    fn bucket() {
        let r = rctx();
        let ts = vec_of(&r, &["2020-01-01T01:02:03Z", "1h30m", "null", "\"x\""]);
        assert_eq!(
            call(&r, "bucket", vec![ts.clone(), const_of(&r, "1h", 4)]),
            [
                "2020-01-01T01:00:00Z",
                "1h",
                "null",
                "error({message:\"bucket: first argument is not a timestamp or duration\",on:\"x\"})"
            ]
        );
        assert_eq!(
            call(&r, "bucket", vec![ts.clone(), const_of(&r, "0s", 4)])[..2],
            ["2020-01-01T01:02:03Z", "1h30m"]
        );
        let bins = vec_of(&r, &["1m", "0s", "1h", "1h"]);
        assert_eq!(
            call(&r, "bucket", vec![ts.clone(), bins])[..2],
            ["2020-01-01T01:02:00Z", "1h30m"]
        );
        assert_eq!(
            call(&r, "bucket", vec![ts, const_of(&r, "1", 4)])[0],
            "error({message:\"bucket: second argument is not a duration\",on:1})"
        );
    }

    #[test]
    fn bucket_views() {
        let r = rctx();
        let hour = 3_600_000_000_000;
        let nanos = vec![hour + 1, i64::MIN, -1, 5 * hour / 2];
        let view = |vec: Any, index: &[u32]| -> Any { View::new(vec, index.into()).into() };
        let bucket = |vec: Any, bin: &str| {
            let bin = const_of(&r, bin, vec.len());
            call(&r, "bucket", vec![vec, bin])
        };
        let index = [3, 0, 0, 2];
        let durs: Any = Int::new(Type::DURATION, nanos.clone()).into();
        assert_eq!(
            bucket(view(durs.clone(), &index), "1h"),
            ["2h", "1h", "1h", "-1h"]
        );
        assert_eq!(bucket(view(durs.clone(), &[0]), "0s"), ["1h1ns"]);
        assert_eq!(
            bucket(view(durs.clone(), &[1, 0]), "1h"),
            ["-292y171d23h47m16.854775808s", "1h"]
        );
        assert!(bucket(view(durs.clone(), &[]), "1h").is_empty());
        assert!(bucket(Empty::new(Type::DURATION).into(), "1h").is_empty());
        // Only the viewed slots are computed, not the vector under the view.
        let out = const_bin(&view(durs.clone(), &index), hour);
        assert!(matches!(&out, Any::Int(v) if v.len() == 4));
        let times = Int::new(Type::TIMESTAMP, nanos).into();
        assert_eq!(
            bucket(view(times, &index), "1h"),
            [
                "1970-01-01T02:00:00Z",
                "1970-01-01T01:00:00Z",
                "1970-01-01T01:00:00Z",
                "1969-12-31T23:00:00Z"
            ]
        );
        let dict: Any = Dict::new(durs.clone(), vec![2, 0], vec![1, 0, 1, 0]).into();
        assert_eq!(bucket(view(dict, &[1, 1, 0]), "1h"), ["1h", "1h", "-1h"]);
        let foo = r.sctx.lookup_type_named("foo", &Type::DURATION).unwrap();
        let named = Named::new(foo, view(durs, &[3, 3])).into();
        assert_eq!(bucket(named, "1h"), ["2h", "2h"]);
    }

    #[test]
    fn now() {
        let r = rctx();
        let mut f = crate::expr::function::new(&r, "now", 0).unwrap();
        assert!(f.needs_input());
        let out = f.call(&[vec_of(&r, &["1", "2"])]);
        assert_eq!(out.len(), 2);
        assert_eq!(out.typ(), superdb_vector::types::Type::TIMESTAMP);
        assert!(superdb_vector::int_value(&out, 0) > 1_700_000_000_000_000_000);
    }

    #[test]
    fn strftime() {
        let r = rctx();
        let ts = vec_of(&r, &["2020-01-02T03:04:05Z", "2021-12-31T23:59:59Z"]);
        assert_eq!(
            call(
                &r,
                "strftime",
                vec![const_of(&r, "\"%Y-%m-%d %H:%M:%S\"", 2), ts.clone()]
            ),
            ["\"2020-01-02 03:04:05\"", "\"2021-12-31 23:59:59\""]
        );
        assert_eq!(
            call(&r, "strftime", vec![const_of(&r, "\"%Q\"", 2), ts.clone()])[0],
            "error({message:\"strftime: failed to compile format: pattern compilation failed: lookup failed: '%Q' was not found in specification set\",on:\"%Q\"})"
        );
        let f = vec_of(&r, &["\"%j\"", "\"%\""]);
        assert_eq!(
            call(&r, "strftime", vec![f, ts.clone()]),
            [
                "\"002\"",
                "error({message:\"strftime: failed to compile format: stray % at the end of pattern\",on:\"%\"})"
            ]
        );
        assert_eq!(
            call(
                &r,
                "strftime",
                vec![const_of(&r, "\"%Y\"", 2), const_of(&r, "1", 2)]
            )[0],
            "error({message:\"strftime: timestamp value required for time arg\",on:1})"
        );
    }
}
