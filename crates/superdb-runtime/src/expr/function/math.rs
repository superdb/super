//! Math, time and network functions (Go's `runtime/expr/function`
//! `math.go`, with `time.go`, `datepart.go`, `datepartfuncs.go`,
//! `networkof.go` and `cidrmatch.go` in the submodules, and `compare`,
//! `greatest` and `least`, which Go implements as `samFunc` wrappers of
//! the sam package's functions).
//!
//! | Module        | Go source                                                  |
//! |---------------|------------------------------------------------------------|
//! | this module   | `math.go`                                                  |
//! | [`gomath`]    | the parts of Go's `math` package used here                 |
//! | [`time`]      | `time.go`                                                  |
//! | [`strftime`]  | `github.com/lestrrat-go/strftime`                          |
//! | [`gotime`]    | the parts of Go's `time.Time` used here                    |
//! | [`datepart`]  | `datepart.go`, `datepartfuncs.go`, sam `datepart.go`       |
//! | [`network`]   | `networkof.go`, `cidrmatch.go`                             |
//! | [`compare`]   | sam `compare.go`, `CompareValues` in sam `sort.go`         |
//! | [`greatest`]  | sam `math.go` (`reducer`)                                  |
//!
//! `erf`, `erfc` and `random` aren't in Go: `erf` and `erfc` are Go's
//! `math.Erf` and `math.Erfc` wrapped like `exp`, and `random` is
//! [`Random`].

use std::sync::Arc;

use superdb_vector::types::Type;
use superdb_vector::{
    Any, Const, Dict, Error as ErrorVec, Float, Int, Kind, Named, combine, float_value, int_value,
    pick, uint_value, under,
};

use super::{Function, Spec};
use crate::context::Context;
use crate::expr::coerce::{int_bits, is_float, is_integer, is_unsigned};
use crate::expr::{CATCH_ALL, catch_first, unsupported};

pub mod compare;
pub mod datepart;
pub mod gomath;
pub mod gotime;
pub mod greatest;
pub mod network;
pub mod strftime;
pub mod time;

/// The function `name` if it's one of this module's.
pub(super) fn lookup(rctx: &Arc<Context>, name: &str) -> Option<Spec> {
    let unary = |name: &'static str, f: fn(f64) -> f64| Spec::unary(UnaryMath::new(rctx, name, f));
    Some(match name {
        "abs" => Spec::unary(Abs::new(rctx)),
        "acos" => unary("acos", gomath::acos),
        "asin" => unary("asin", gomath::asin),
        "atan" => unary("atan", gomath::atan),
        "atan2" => Spec::new(Atan2::new(rctx), 2, 2),
        "ceil" => Spec::unary(Ceil::new(rctx)),
        "cos" => unary("cos", gomath::cos),
        "erf" => unary("erf", gomath::erf),
        "erfc" => unary("erfc", gomath::erfc),
        "exp" => unary("exp", gomath::exp),
        "floor" => Spec::unary(Floor::new(rctx)),
        "log" => Spec::unary(Log::new(rctx)),
        "pi" => Spec::new(Pi, 0, 0),
        "pow" => Spec::new(Pow::new(rctx), 2, 2),
        "random" => Spec::unary(Random::new(rctx)),
        "round" => Spec::unary(Round::new(rctx)),
        "sin" => unary("sin", gomath::sin),
        "sqrt" => Spec::unary(Sqrt::new(rctx)),
        "tan" => unary("tan", gomath::tan),
        "bucket" => Spec::new(time::Bucket::new(rctx, name), 2, 2),
        "now" => Spec::new(time::Now, 0, 0),
        "strftime" => Spec::new(time::Strftime::new(rctx), 2, 2),
        "date_part" => Spec::new(datepart::DatePart::new(rctx), 2, 2),
        "network_of" => Spec::new(network::NetworkOf::new(rctx), 1, 2),
        "cidr_match" => Spec::new(network::CidrMatch::new(rctx), 2, 2),
        "compare" => Spec::new(compare::Compare::new(rctx), 2, 3),
        "greatest" => Spec::new(greatest::Reducer::new(rctx, "greatest", true), 1, -1),
        "least" => Spec::new(greatest::Reducer::new(rctx, "least", false), 1, -1),
        _ => return None,
    })
}

/// Go's `isNumeric`: like `super.IsNumber` but excluding durations and
/// times.
pub(crate) fn is_numeric(id: u32) -> bool {
    is_integer(id) || is_float(id)
}

/// Whether the values of `vec` can be read as numbers, i.e., its kind is
/// int, uint or float.  A vector of a numeric type whose values aren't
/// implemented (e.g., int128) can't.
fn has_number_values(vec: &Any) -> bool {
    matches!(vec.kind(), Kind::Int | Kind::Uint | Kind::Float)
}

/// The value at `slot` of the numeric vector `vec` as a float64 (Go's
/// `cast.To(sctx, vec, super.TypeFloat64)` followed by `FloatValue`).
fn float64_at(vec: &Any, slot: u32) -> f64 {
    match vec.kind() {
        Kind::Float => float_value(vec, slot),
        Kind::Uint => uint_value(vec, slot) as f64,
        _ => int_value(vec, slot) as f64,
    }
}

/// Go's `NewFloat`, which Go allows for a named float type, as a named
/// vector of a float vector, since a float vector here must have a
/// float type.
fn new_float(typ: &Type, values: Vec<f64>) -> Any {
    match typ {
        Type::Named(_) => Named::new(typ.clone(), new_float(typ.under(), values)).into(),
        _ => Float::new(typ.clone(), values).into(),
    }
}

/// [`new_float`] for a constant.
fn new_const_float(typ: &Type, v: f64, len: u32) -> Any {
    Const::new(new_float(typ, vec![v]), len).into()
}

/// The `not yet supported` error for a numeric vector whose values can't
/// be read.
fn unsupported_values(rctx: &Context, name: &str, vec: &Any) -> Any {
    unsupported(rctx, &format!("{name} of type {}", vec.typ()), vec.len())
}

/// Go's `Abs`.
pub struct Abs {
    rctx: Arc<Context>,
}

impl Abs {
    fn new(rctx: &Arc<Context>) -> Abs {
        Abs { rctx: rctx.clone() }
    }

    fn abs(&self, vec: &Any) -> Any {
        match vec {
            Any::Const(_) => {
                let typ = vec.typ();
                if is_float(typ.id()) {
                    let v = float_value(vec, 0).abs();
                    return new_const_float(&typ, v, vec.len());
                }
                let v = int_abs(&typ, int_value(vec, 0));
                Const::new_int(typ, v, vec.len()).into()
            }
            // A view of flat values (an unnested array, a subquery's input)
            // can look into a vector many times its length: only the viewed
            // slots.
            Any::View(v) => match &v.any {
                Any::Float(f) => {
                    let floats = v
                        .index
                        .iter()
                        .map(|&i| f.values[i as usize].abs())
                        .collect();
                    new_float(&f.typ, floats)
                }
                Any::Int(iv) => {
                    let ints = v
                        .index
                        .iter()
                        .map(|&i| int_abs(&iv.typ, iv.values[i as usize]))
                        .collect();
                    Int::new(iv.typ.clone(), ints).into()
                }
                _ => pick(&self.abs(&v.any), &v.index),
            },
            Any::Dict(d) => Dict::new(self.abs(&d.any), d.index.clone(), d.counts.clone()).into(),
            Any::Int(v) => {
                let ints = v.values.iter().map(|&x| int_abs(&v.typ, x)).collect();
                Int::new(v.typ.clone(), ints).into()
            }
            Any::Float(v) => {
                let floats = v.values.iter().map(|v| v.abs()).collect();
                new_float(&v.typ, floats)
            }
            // Go panics on any other vector, which is either empty (and
            // so has no values to take the absolute value of) or a
            // wrapper not seen here.
            _ if vec.is_empty() => vec.clone(),
            _ => unsupported_values(&self.rctx, "abs", vec),
        }
    }
}

impl Function for Abs {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "abs") {
            return vec;
        }
        let vec = under(&args[0]);
        let id = vec.typ().id();
        if is_unsigned(id) {
            return vec.clone();
        }
        if is_numeric(id) || id == Type::DURATION.id() {
            if !has_number_values(vec) {
                return unsupported_values(&self.rctx, "abs", vec);
            }
            return self.abs(vec);
        }
        ErrorVec::new_wrapped(sctx, "abs: not a number", vec).into()
    }
}

/// The absolute value of `v`, an integer of type `typ`, except that the
/// least integer of the type, whose absolute value the type can't hold,
/// is itself, as Go's is for int64.  (Go gives 128 for abs(-128::int8),
/// which isn't an int8; see port/DIVERGENCES.md.)
fn int_abs(typ: &Type, v: i64) -> i64 {
    let bits = int_bits(typ).unwrap_or(64);
    if v == i64::MIN >> (64 - bits) {
        return v;
    }
    v.wrapping_abs()
}

/// Go's `Atan2`.
pub struct Atan2 {
    rctx: Arc<Context>,
}

impl Atan2 {
    fn new(rctx: &Arc<Context>) -> Atan2 {
        Atan2 { rctx: rctx.clone() }
    }
}

impl Function for Atan2 {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "atan2") {
            return vec;
        }
        let (y, x) = (under(&args[0]), under(&args[1]));
        if !is_numeric(y.typ().id()) {
            return ErrorVec::new_wrapped(sctx, "atan2: not a number", y).into();
        }
        if !is_numeric(x.typ().id()) {
            return ErrorVec::new_wrapped(sctx, "atan2: not a number", x).into();
        }
        for vec in [y, x] {
            if !has_number_values(vec) {
                return unsupported_values(&self.rctx, "atan2", vec);
            }
        }
        let vals = (0..y.len())
            .map(|i| gomath::atan2(float64_at(y, i), float64_at(x, i)))
            .collect();
        Float::new(Type::FLOAT64, vals).into()
    }
}

/// Go's `Ceil` and `Floor`, which differ only in their names and
/// rounding functions.
pub struct Rounder {
    rctx: Arc<Context>,
    name: &'static str,
    f: fn(f64) -> f64,
}

impl Rounder {
    fn round(&self, vec: &Any) -> Any {
        match vec {
            Any::Const(_) => {
                let v = (self.f)(float_value(vec, 0));
                new_const_float(&vec.typ(), v, vec.len())
            }
            // Only the viewed slots of a view of floats (see `Abs::abs`).
            Any::View(v) => match &v.any {
                Any::Float(f) => {
                    let floats = v
                        .index
                        .iter()
                        .map(|&i| (self.f)(f.values[i as usize]))
                        .collect();
                    new_float(&f.typ, floats)
                }
                _ => pick(&self.round(&v.any), &v.index),
            },
            Any::Dict(d) => Dict::new(self.round(&d.any), d.index.clone(), d.counts.clone()).into(),
            Any::Float(v) => {
                let floats = v.values.iter().map(|&v| (self.f)(v)).collect();
                new_float(&v.typ, floats)
            }
            _ if vec.is_empty() => vec.clone(),
            _ => unsupported_values(&self.rctx, self.name, vec),
        }
    }
}

impl Function for Rounder {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, self.name) {
            return vec;
        }
        let vec = under(&args[0]);
        let id = vec.typ().id();
        if is_float(id) {
            return self.round(vec);
        }
        if is_numeric(id) {
            return vec.clone();
        }
        ErrorVec::new_wrapped(sctx, &format!("{}: not a number", self.name), vec).into()
    }
}

/// Go's `Ceil`.
pub struct Ceil;

impl Ceil {
    #[allow(clippy::new_ret_no_self)]
    fn new(rctx: &Arc<Context>) -> Rounder {
        Rounder {
            rctx: rctx.clone(),
            name: "ceil",
            f: f64::ceil,
        }
    }
}

/// Go's `Floor`.
pub struct Floor;

impl Floor {
    #[allow(clippy::new_ret_no_self)]
    fn new(rctx: &Arc<Context>) -> Rounder {
        Rounder {
            rctx: rctx.clone(),
            name: "floor",
            f: f64::floor,
        }
    }
}

/// Go's `Log`.
pub struct Log {
    rctx: Arc<Context>,
}

impl Log {
    fn new(rctx: &Arc<Context>) -> Log {
        Log { rctx: rctx.clone() }
    }
}

impl Function for Log {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "log") {
            return vec;
        }
        let arg = under(&args[0]);
        if !is_numeric(arg.typ().id()) {
            return ErrorVec::new_wrapped(sctx, "log: not a number", arg).into();
        }
        if !has_number_values(arg) {
            return unsupported_values(&self.rctx, "log", arg);
        }
        let mut errs = Vec::new();
        let mut floats = Vec::new();
        for i in 0..arg.len() {
            let v = float64_at(arg, i);
            if v <= 0.0 {
                errs.push(i);
                continue;
            }
            floats.push(gomath::log(v));
        }
        let out: Any = Float::new(Type::FLOAT64, floats).into();
        if !errs.is_empty() {
            let err = ErrorVec::new_wrapped(sctx, "log: illegal argument", &pick(arg, &errs));
            return combine(&out, &errs, err.into());
        }
        out
    }
}

/// Go's `Pi`.
pub struct Pi;

impl Function for Pi {
    fn call(&mut self, args: &[Any]) -> Any {
        Const::new_float(Type::FLOAT64, std::f64::consts::PI, args[0].len()).into()
    }

    fn needs_input(&self) -> bool {
        true
    }
}

/// Go's `Pow`.
pub struct Pow {
    rctx: Arc<Context>,
}

impl Pow {
    fn new(rctx: &Arc<Context>) -> Pow {
        Pow { rctx: rctx.clone() }
    }
}

impl Function for Pow {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "pow") {
            return vec;
        }
        let (a, b) = (under(&args[0]), under(&args[1]));
        if !is_numeric(a.typ().id()) {
            return ErrorVec::new_wrapped(sctx, "pow: not a number", &args[0]).into();
        }
        if !is_numeric(b.typ().id()) {
            return ErrorVec::new_wrapped(sctx, "pow: not a number", &args[1]).into();
        }
        for vec in [a, b] {
            if !has_number_values(vec) {
                return unsupported_values(&self.rctx, "pow", vec);
            }
        }
        let vals = (0..a.len())
            .map(|i| gomath::pow(float64_at(a, i), float64_at(b, i)))
            .collect();
        Float::new(Type::FLOAT64, vals).into()
    }
}

/// `random(seed)`: a float64 in [0, 1) that is a function of the number
/// `seed` alone, so a query gives the same values however its input is
/// split into batches or spread over threads, and on every run.  The
/// seed is a position in the SplitMix64 sequence seeded with 0:
/// `random(s)` is its output number `s+1` (see [`random_of`]), with the
/// top 53 bits scaled to [0, 1).  So `random(0)`, `random(1)`, ... are
/// that sequence, which passes BigCrush, and `random(seed*1000 + i)` for
/// `i` in 0..999 gives each seed its own run of it.
///
/// An integer seed is taken as its 64 bits (two's complement for a
/// negative one, so `random(-1)` is `random(18446744073709551615::uint64)`),
/// and an integral float in int64's range as that integer, so
/// `random(2.)` is `random(2)`.  Another float is taken as its IEEE bits,
/// so it collides with the integer with those bits (`random(0.5)` is
/// `random(4602678819172646912)`), and a float16 or float32 seed is
/// widened to float64 first, so `random(0.1::float32)` isn't
/// `random(0.1)`.  NaN and ±Inf seeds are errors.
pub struct Random {
    rctx: Arc<Context>,
}

impl Random {
    fn new(rctx: &Arc<Context>) -> Random {
        Random { rctx: rctx.clone() }
    }
}

impl Function for Random {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "random") {
            return vec;
        }
        let arg = under(&args[0]);
        if !is_numeric(arg.typ().id()) {
            return ErrorVec::new_wrapped(sctx, "random: not a number", arg).into();
        }
        if !has_number_values(arg) {
            return unsupported_values(&self.rctx, "random", arg);
        }
        let mut errs = Vec::new();
        let mut floats = Vec::with_capacity(arg.len() as usize);
        for i in 0..arg.len() {
            let seed = match arg.kind() {
                Kind::Float => {
                    let v = float_value(arg, i);
                    if !v.is_finite() {
                        errs.push(i);
                        continue;
                    }
                    float_seed(v)
                }
                Kind::Uint => uint_value(arg, i),
                _ => int_value(arg, i) as u64,
            };
            floats.push(random_of(seed));
        }
        let out: Any = Float::new(Type::FLOAT64, floats).into();
        if !errs.is_empty() {
            let err = ErrorVec::new_wrapped(sctx, "random: illegal argument", &pick(arg, &errs));
            return combine(&out, &errs, err.into());
        }
        out
    }
}

/// The seed of [`Random`] for the finite float `v`.
fn float_seed(v: f64) -> u64 {
    const TWO63: f64 = 9223372036854775808.0;
    if v.fract() == 0.0 && (-TWO63..TWO63).contains(&v) {
        // -0. is 0.
        return v as i64 as u64;
    }
    v.to_bits()
}

/// Output number `seed+1` (mod 2^64) of SplitMix64 seeded with 0
/// (Steele, Lea and Flood, "Fast splittable pseudorandom number
/// generators", OOPSLA 2014; the constants are Vigna's `splitmix64.c`),
/// as a float64 in [0, 1).  SplitMix64's state after `n` steps is `n`
/// times its increment, so any output is computed directly.  Seed -1 is
/// output number 0, the state 0, whose output is 0, so `random(-1)` is 0.
pub(crate) fn random_of(seed: u64) -> f64 {
    (splitmix64(seed.wrapping_add(1).wrapping_mul(GOLDEN_GAMMA)) >> 11) as f64
        * (1.0 / (1u64 << 53) as f64)
}

/// SplitMix64's increment.
const GOLDEN_GAMMA: u64 = 0x9e37_79b9_7f4a_7c15;

/// SplitMix64's output function for the state `z`.
fn splitmix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Go's `Round`.
pub struct Round {
    rctx: Arc<Context>,
}

impl Round {
    fn new(rctx: &Arc<Context>) -> Round {
        Round { rctx: rctx.clone() }
    }
}

impl Function for Round {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "round") {
            return vec;
        }
        let vec = &args[0];
        let id = vec.typ().id();
        if is_float(id) {
            if !has_number_values(vec) {
                return unsupported_values(&self.rctx, "round", vec);
            }
            // Go's math.Round, like Rust's, rounds half away from zero.
            let vals = (0..vec.len())
                .map(|i| float_value(vec, i).round())
                .collect();
            return new_float(&vec.typ(), vals);
        }
        if is_numeric(id) {
            return vec.clone();
        }
        ErrorVec::new_wrapped(sctx, "round: not a number", vec).into()
    }
}

/// Go's `Sqrt`.
pub struct Sqrt {
    rctx: Arc<Context>,
}

impl Sqrt {
    fn new(rctx: &Arc<Context>) -> Sqrt {
        Sqrt { rctx: rctx.clone() }
    }
}

impl Function for Sqrt {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "sqrt") {
            return vec;
        }
        let vec = under(&args[0]);
        if !is_numeric(vec.typ().id()) {
            return ErrorVec::new_wrapped(sctx, "sqrt: not a number", vec).into();
        }
        if !has_number_values(vec) {
            return unsupported_values(&self.rctx, "sqrt", vec);
        }
        let vals = (0..vec.len()).map(|i| float64_at(vec, i).sqrt()).collect();
        Float::new(Type::FLOAT64, vals).into()
    }
}

/// Go's `unaryMath`: a function like sin that takes a number and returns
/// a float64.  A NaN computed from an argument that isn't NaN (e.g.,
/// asin(2)) is an error, as in log.
pub struct UnaryMath {
    rctx: Arc<Context>,
    name: &'static str,
    f: fn(f64) -> f64,
}

impl UnaryMath {
    fn new(rctx: &Arc<Context>, name: &'static str, f: fn(f64) -> f64) -> UnaryMath {
        UnaryMath {
            rctx: rctx.clone(),
            name,
            f,
        }
    }
}

impl Function for UnaryMath {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, self.name) {
            return vec;
        }
        let arg = under(&args[0]);
        if !is_numeric(arg.typ().id()) {
            let msg = format!("{}: not a number", self.name);
            return ErrorVec::new_wrapped(sctx, &msg, arg).into();
        }
        if !has_number_values(arg) {
            return unsupported_values(&self.rctx, self.name, arg);
        }
        let mut errs = Vec::new();
        let mut floats = Vec::with_capacity(arg.len() as usize);
        for i in 0..arg.len() {
            let v = float64_at(arg, i);
            let f = (self.f)(v);
            if f.is_nan() && !v.is_nan() {
                errs.push(i);
                continue;
            }
            floats.push(f);
        }
        let out: Any = Float::new(Type::FLOAT64, floats).into();
        if !errs.is_empty() {
            let msg = format!("{}: illegal argument", self.name);
            let err = ErrorVec::new_wrapped(sctx, &msg, &pick(arg, &errs));
            return combine(&out, &errs, err.into());
        }
        out
    }
}

/// `vec` as a vector, for the tests.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Arc;

    use superdb_vector::{Any, Const, to_values};

    use crate::context::Context;
    use crate::expr::function;

    /// A runtime context for tests.
    pub fn rctx() -> Arc<Context> {
        Context::new(superdb::Context::new())
    }

    /// A vector of the SUP values `vals`, built through a dynamic
    /// builder so it has the vector structure the parser gives.
    pub fn vec_of(rctx: &Arc<Context>, vals: &[&str]) -> Any {
        let mut b = superdb_vector::DynamicValueBuilder::new();
        for v in vals {
            let v = superdb::sup::parse_value(&rctx.sctx, v).unwrap();
            b.write_value(&rctx.sctx, &v);
        }
        b.build(&rctx.sctx)
    }

    /// A constant of the SUP value `val` of length `n`.
    pub fn const_of(rctx: &Arc<Context>, val: &str, n: u32) -> Any {
        let v = superdb::sup::parse_value(&rctx.sctx, val).unwrap();
        Const::from_super_value(&rctx.sctx, &v, n).into()
    }

    /// The values of `vec` in SUP.
    pub fn sup(vec: &Any) -> Vec<String> {
        let mut f = superdb::sup::Formatter::new();
        to_values(vec)
            .unwrap()
            .iter()
            .map(|v| f.format(v))
            .collect()
    }

    /// Calls the function `name` on `args` as a Call does.
    pub fn call(rctx: &Arc<Context>, name: &str, args: Vec<Any>) -> Vec<String> {
        let mut f = function::new(rctx, name, args.len()).unwrap();
        let out = crate::expr::apply_all(f.apply_opt(), |vecs| f.call(vecs), args);
        sup(&out)
    }
}

#[cfg(test)]
mod tests {
    use superdb_vector::types::Type;
    use superdb_vector::{Any, Dict, Named, View};

    use super::testing::*;
    use crate::expr::function;

    #[test]
    fn abs() {
        let r = rctx();
        let v = vec_of(&r, &["-1", "2", "-9223372036854775808"]);
        assert_eq!(
            call(&r, "abs", vec![v.clone()]),
            ["1", "2", "-9223372036854775808"]
        );
        let w = vec_of(
            &r,
            &[
                "-128::int8",
                "-127::int8",
                "-32768::int16",
                "-2147483648::int32",
            ],
        );
        assert_eq!(
            call(&r, "abs", vec![w]),
            [
                "-128::int8",
                "127::int8",
                "-32768::int16",
                "-2147483648::int32"
            ]
        );
        let c = const_of(&r, "-1.5", 2);
        assert_eq!(call(&r, "abs", vec![c]), ["1.5", "1.5"]);
        let view: superdb_vector::Any = View::new(v.clone(), vec![2, 0]).into();
        assert_eq!(call(&r, "abs", vec![view]), ["-9223372036854775808", "1"]);
        let dict: superdb_vector::Any = Dict::new(v, vec![0, 0, 1], vec![2, 1, 0]).into();
        assert_eq!(call(&r, "abs", vec![dict]), ["1", "1", "2"]);
        let u = vec_of(&r, &["1::uint8", "\"a\"", "null", "error(1)", "-1h"]);
        assert_eq!(
            call(&r, "abs", vec![u]),
            [
                "1::uint8",
                "error({message:\"abs: not a number\",on:\"a\"})",
                "null",
                "error({message:\"abs: error value encountered\",on:error(1)})",
                "1h"
            ]
        );
    }

    #[test]
    fn ceil_floor_round() {
        let r = rctx();
        let v = vec_of(&r, &["-1.5", "2.5", "3", "-0.5::float32"]);
        assert_eq!(
            call(&r, "ceil", vec![v.clone()]),
            ["-1.", "3.", "3", "-0.::float32"]
        );
        assert_eq!(
            call(&r, "floor", vec![v.clone()]),
            ["-2.", "2.", "3", "-1.::float32"]
        );
        assert_eq!(
            call(&r, "round", vec![v]),
            ["-2.", "3.", "3", "-1.::float32"]
        );
        let c = const_of(&r, "2.5", 2);
        assert_eq!(call(&r, "round", vec![c.clone()]), ["3.", "3."]);
        assert_eq!(call(&r, "ceil", vec![c]), ["3.", "3."]);
    }

    #[test]
    fn named() {
        let r = rctx();
        let foo = r.sctx.lookup_type_named("foo", &Type::FLOAT64).unwrap();
        let v: Any = Named::new(foo, vec_of(&r, &["1.5"])).into();
        assert_eq!(
            call(&r, "round", vec![v.clone()]),
            ["type foo=float64\n2.::foo"]
        );
        assert_eq!(call(&r, "ceil", vec![v.clone()]), ["2."]);
        assert_eq!(call(&r, "sqrt", vec![v]), ["1.224744871391589"]);
    }

    #[test]
    fn log_unary() {
        let r = rctx();
        let v = vec_of(&r, &["1", "0", "-1::int8", "4::uint8", "NaN", "+Inf"]);
        assert_eq!(
            call(&r, "log", vec![v.clone()]),
            [
                "0.",
                "error({message:\"log: illegal argument\",on:0})",
                "error({message:\"log: illegal argument\",on:-1::int8})",
                "1.3862943611198906",
                "NaN",
                "+Inf"
            ]
        );
        assert_eq!(
            call(&r, "asin", vec![v]),
            [
                "1.5707963267948966",
                "0.",
                "-1.5707963267948966",
                "error({message:\"asin: illegal argument\",on:4::uint8})",
                "NaN",
                "error({message:\"asin: illegal argument\",on:+Inf})"
            ]
        );
        assert_eq!(call(&r, "log", vec![vec_of(&r, &[])]), Vec::<String>::new());
    }

    #[test]
    fn pow_atan2() {
        let r = rctx();
        let a = vec_of(&r, &["2", "-1", "1::uint64", "\"x\""]);
        let b = vec_of(&r, &["0.5", "+Inf", "-Inf", "1"]);
        assert_eq!(
            call(&r, "pow", vec![a.clone(), b.clone()]),
            [
                "1.4142135623730951",
                "1.",
                "1.",
                "error({message:\"pow: not a number\",on:\"x\"})"
            ]
        );
        assert_eq!(
            call(&r, "atan2", vec![a, b]),
            [
                "1.3258176636680323",
                "-0.",
                "3.141592653589793",
                "error({message:\"atan2: not a number\",on:\"x\"})"
            ]
        );
    }

    #[test]
    fn pi() {
        let r = rctx();
        let v = vec_of(&r, &["1", "2"]);
        let mut f = function::new(&r, "pi", 0).unwrap();
        assert!(f.needs_input());
        assert_eq!(
            sup(&f.call(&[v])),
            ["3.141592653589793", "3.141592653589793"]
        );
        assert_eq!(
            function::new(&r, "pi", 1).err().unwrap().to_string(),
            "too many arguments"
        );
    }

    #[test]
    fn erf_erfc() {
        let r = rctx();
        let v = vec_of(
            &r,
            &[
                "0",
                "-0.",
                "0.5",
                "-0.5",
                "1",
                "-1",
                "3",
                "-3",
                "6",
                "-6",
                "1e-300",
                "1::int8",
                "1::uint64",
                "NaN",
                "+Inf",
                "-Inf",
                "null",
                "\"1\"",
                "error(1)",
            ],
        );
        assert_eq!(
            call(&r, "erf", vec![v.clone()]),
            [
                "0.",
                "-0.",
                "0.5204998778130465",
                "-0.5204998778130465",
                "0.8427007929497149",
                "-0.8427007929497149",
                "0.9999779095030014",
                "-0.9999779095030014",
                "1.",
                "-1.",
                "1.1283791670955126e-300",
                "0.8427007929497149",
                "0.8427007929497149",
                "NaN",
                "1.",
                "-1.",
                "null",
                "error({message:\"erf: not a number\",on:\"1\"})",
                "error({message:\"erf: error value encountered\",on:error(1)})"
            ]
        );
        assert_eq!(
            call(&r, "erfc", vec![v]),
            [
                "1.",
                "1.",
                "0.4795001221869535",
                "1.5204998778130465",
                "0.15729920705028513",
                "1.8427007929497148",
                "2.2090496998585438e-05",
                "1.9999779095030015",
                "2.151973671249891e-17",
                "2.",
                "1.",
                "0.15729920705028513",
                "0.15729920705028513",
                "NaN",
                "0.",
                "2.",
                "null",
                "error({message:\"erfc: not a number\",on:\"1\"})",
                "error({message:\"erfc: error value encountered\",on:error(1)})"
            ]
        );
    }

    #[test]
    fn random_values() {
        let r = rctx();
        // random(0) is the first output of SplitMix64 seeded with 0,
        // 0xe220a8397b1dcdaf, and random(-1) its state-0 output, 0.
        assert_eq!(
            super::random_of(0),
            (0xe220_a839_7b1d_cdafu64 >> 11) as f64 / (1u64 << 53) as f64
        );
        assert_eq!(super::random_of(u64::MAX), 0.0);
        let v = vec_of(
            &r,
            &[
                "0",
                "2",
                "2.",
                "-0.",
                "2::uint8",
                "-1",
                "18446744073709551615::uint64",
                "0.5",
                "NaN",
                "-Inf",
                "null",
                "\"1\"",
                "error(1)",
            ],
        );
        let out = call(&r, "random", vec![v]);
        assert_eq!(out[0], out[3], "random(-0.) is random(0)");
        assert_eq!(out[1], out[2], "random(2.) is random(2)");
        assert_eq!(out[1], out[4], "random(2::uint8) is random(2)");
        assert_eq!(out[5], "0.");
        assert_eq!(out[5], out[6], "random(-1) is random(2^64-1)");
        assert_ne!(out[0], out[7]);
        assert_eq!(
            out[8..],
            [
                "error({message:\"random: illegal argument\",on:NaN})",
                "error({message:\"random: illegal argument\",on:-Inf})",
                "null",
                "error({message:\"random: not a number\",on:\"1\"})",
                "error({message:\"random: error value encountered\",on:error(1)})"
            ]
        );
        // The documented collisions.
        let v = vec_of(&r, &["0.5", "4602678819172646912", "0.1::float32", "0.1"]);
        let out = call(&r, "random", vec![v]);
        assert_eq!(out[0], out[1]);
        assert_ne!(out[2], out[3]);
        // A constant seed gives a constant.
        let c = const_of(&r, "7", 3);
        let out = call(&r, "random", vec![c]);
        assert!(out.iter().all(|x| *x == out[0]));
    }

    /// random over 10^5 consecutive seeds: in [0, 1), uniform by a χ²
    /// test on 100 bins, with uniform moments, and with no correlation
    /// between neighboring seeds.
    #[test]
    fn random_distribution() {
        const N: usize = 100_000;
        const BINS: usize = 100;
        let xs: Vec<f64> = (0..N as u64 + 1).map(super::random_of).collect();
        assert!(xs.iter().all(|&x| (0.0..1.0).contains(&x)));
        let mut counts = [0usize; BINS];
        for &x in &xs[..N] {
            counts[(x * BINS as f64) as usize] += 1;
        }
        let e = (N / BINS) as f64;
        let chi2: f64 = counts.iter().map(|&c| (c as f64 - e).powi(2) / e).sum();
        // The 99.9th percentile of χ² with 99 degrees of freedom is 148.2.
        assert!(chi2 < 148.2, "chi2 {chi2}");
        let n = N as f64;
        let mean = xs[..N].iter().sum::<f64>() / n;
        let var = xs[..N].iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n;
        // The standard error of the mean is sqrt(1/12/N) ≈ 0.0009, and
        // of the variance about 0.0002.
        assert!((mean - 0.5).abs() < 0.004, "mean {mean}");
        assert!((var - 1.0 / 12.0).abs() < 0.001, "var {var}");
        let cov = (0..N)
            .map(|i| (xs[i] - mean) * (xs[i + 1] - mean))
            .sum::<f64>()
            / n;
        let corr = cov / var;
        // The standard error of the correlation is 1/sqrt(N) ≈ 0.003.
        assert!(corr.abs() < 0.015, "corr {corr}");
        // Seeds spaced as in random(seed*1000 + i) are no more related.
        let ys: Vec<f64> = (0..N as u64).map(|s| super::random_of(s * 1000)).collect();
        let my = ys.iter().sum::<f64>() / n;
        let cyz = (0..N - 1)
            .map(|i| (ys[i] - my) * (ys[i + 1] - my))
            .sum::<f64>()
            / n;
        assert!((cyz / var).abs() < 0.015, "corr {}", cyz / var);
    }

    #[test]
    fn random_max() {
        // The largest value is 1 - 2^-53, never 1.
        let top = (u64::MAX >> 11) as f64 * (1.0 / (1u64 << 53) as f64);
        assert!(top < 1.0);
        assert_eq!(top, 1.0 - f64::EPSILON / 2.0);
    }
}
