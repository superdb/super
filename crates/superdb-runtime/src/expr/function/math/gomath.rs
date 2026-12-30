//! The functions of Go's `math` package that the math functions use, as
//! Go implements them in Go (`sin.go`, `tan.go`, `trig_reduce.go`,
//! `asin.go`, `atan.go`, `atan2.go`, `exp.go`, `log.go`, `pow.go`,
//! `frexp.go`, `ldexp.go`, `modf.go`, `erf.go`), so results match Go's
//! rather than the platform's C library, whose last bits often differ.
//!
//! Go's results aren't the same on every platform: its compiler fuses a
//! multiply feeding an add or subtract into one fused multiply-add on
//! arm64 (but not on amd64), and `Exp` is in assembly on both.  This
//! port follows Go on arm64, the platform its results were checked on,
//! so each `a + x*y` (or `a - x*y`, `x*y - a`) that Go's arm64 compiler
//! fuses is a [`fma`] here, and [`exp`] follows `exp_arm64.s`.  On amd64,
//! Go's results differ from these in the last bit for about one argument
//! in a hundred (see port/DIVERGENCES.md).

// The constants are Go's, as written there.
#![allow(clippy::excessive_precision, clippy::approx_constant)]

use std::f64::consts::PI;

/// `x*y + a` with one rounding, as arm64's fused multiply-adds compute
/// it.
fn fma(x: f64, y: f64, a: f64) -> f64 {
    x.mul_add(y, a)
}

const SHIFT: u32 = 52;
const MASK: u64 = 0x7ff;
const BIAS: i64 = 1023;
const SMALLEST_NORMAL: f64 = 2.2250738585072014e-308;

/// Go's `normalize`: `x` and an exponent such that the result times two
/// to the exponent is `x`, with the result normal.
fn normalize(x: f64) -> (f64, i64) {
    if x.abs() < SMALLEST_NORMAL {
        return (x * (1u64 << 52) as f64, -52);
    }
    (x, 0)
}

/// Go's `math.Frexp`.
pub fn frexp(f: f64) -> (f64, i64) {
    if f == 0.0 || f.is_infinite() || f.is_nan() {
        return (f, 0);
    }
    let (f, mut exp) = normalize(f);
    let mut x = f.to_bits();
    exp += ((x >> SHIFT) & MASK) as i64 - BIAS + 1;
    x &= !(MASK << SHIFT);
    x |= ((-1 + BIAS) as u64) << SHIFT;
    (f64::from_bits(x), exp)
}

/// Go's `math.Ldexp`.
pub fn ldexp(frac: f64, exp: i64) -> f64 {
    if frac == 0.0 || frac.is_infinite() || frac.is_nan() {
        return frac;
    }
    let (frac, e) = normalize(frac);
    let mut exp = exp.saturating_add(e);
    let mut x = frac.to_bits();
    exp = exp.saturating_add(((x >> SHIFT) & MASK) as i64 - BIAS);
    if exp < -1075 {
        return 0f64.copysign(frac);
    }
    if exp > 1023 {
        return if frac < 0.0 {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    let mut m = 1.0;
    if exp < -1022 {
        exp += 53;
        m = 1.0 / (1u64 << 53) as f64;
    }
    x &= !(MASK << SHIFT);
    x |= ((exp + BIAS) as u64) << SHIFT;
    m * f64::from_bits(x)
}

/// Go's `math.Modf`.
pub fn modf(f: f64) -> (f64, f64) {
    if f < 1.0 {
        if f < 0.0 {
            let (i, frac) = modf(-f);
            return (-i, -frac);
        }
        if f == 0.0 {
            return (f, f);
        }
        return (0.0, f);
    }
    let mut x = f.to_bits();
    let e = ((x >> SHIFT) & MASK) as i64 - BIAS;
    if e < 64 - 12 {
        x &= !((1u64 << (64 - 12 - e)) - 1);
    }
    let i = f64::from_bits(x);
    (i, f - i)
}

const PI4A: f64 = 7.85398125648498535156e-1;
const PI4B: f64 = 3.77489470793079817668e-8;
const PI4C: f64 = 2.69515142907905952645e-15;
const REDUCE_THRESHOLD: f64 = (1u64 << 29) as f64;

const SIN: [f64; 6] = [
    1.58962301576546568060e-10,
    -2.50507477628578072866e-8,
    2.75573136213857245213e-6,
    -1.98412698295895385996e-4,
    8.33333333332211858878e-3,
    -1.66666666666666307295e-1,
];

const COS: [f64; 6] = [
    -1.13585365213876817300e-11,
    2.08757008419747316778e-9,
    -2.75573141792967388112e-7,
    2.48015872888517045348e-5,
    -1.38888888888730564116e-3,
    4.16666666666665929218e-2,
];

/// The octant and remainder of `x`, which is nonnegative and finite (the
/// range reduction shared by Go's `sin`, `cos` and `tan`).
fn reduce(x: f64, tan: bool) -> (u64, f64) {
    if x >= REDUCE_THRESHOLD {
        return trig_reduce(x);
    }
    let mut j = (x * (4.0 / PI)) as u64;
    let mut y = j as f64;
    if j & 1 == 1 {
        j += 1;
        y += 1.0;
    }
    if !tan {
        j &= 7;
    }
    (j, fma(-y, PI4C, fma(-y, PI4B, fma(-y, PI4A, x))))
}

/// Go's `z + z*zz*((((((_sin[0]*zz)+_sin[1])*zz+_sin[2])*zz+_sin[3])*zz+_sin[4])*zz+_sin[5])`.
fn sin_poly(z: f64, zz: f64) -> f64 {
    let p = SIN[1..].iter().fold(SIN[0], |p, &c| fma(p, zz, c));
    fma(z * zz, p, z)
}

/// Go's `1.0 - 0.5*zz + zz*zz*((((((_cos[0]*zz)+_cos[1])*zz+_cos[2])*zz+_cos[3])*zz+_cos[4])*zz+_cos[5])`.
fn cos_poly(zz: f64) -> f64 {
    let p = COS[1..].iter().fold(COS[0], |p, &c| fma(p, zz, c));
    fma(zz * zz, p, fma(-0.5, zz, 1.0))
}

/// Go's `math.Cos`.
pub fn cos(x: f64) -> f64 {
    if x.is_nan() || x.is_infinite() {
        return f64::NAN;
    }
    let mut sign = false;
    let (mut j, z) = reduce(x.abs(), false);
    if j > 3 {
        j -= 4;
        sign = !sign;
    }
    if j > 1 {
        sign = !sign;
    }
    let zz = z * z;
    let y = if j == 1 || j == 2 {
        sin_poly(z, zz)
    } else {
        cos_poly(zz)
    };
    if sign { -y } else { y }
}

/// Go's `math.Sin`.
pub fn sin(x: f64) -> f64 {
    if x == 0.0 || x.is_nan() {
        return x;
    }
    if x.is_infinite() {
        return f64::NAN;
    }
    let mut sign = x < 0.0;
    let (mut j, z) = reduce(x.abs(), false);
    if j > 3 {
        sign = !sign;
        j -= 4;
    }
    let zz = z * z;
    let y = if j == 1 || j == 2 {
        cos_poly(zz)
    } else {
        sin_poly(z, zz)
    };
    if sign { -y } else { y }
}

const TAN_P: [f64; 3] = [
    -1.30936939181383777646e4,
    1.15351664838587416140e6,
    -1.79565251976484877988e7,
];

const TAN_Q: [f64; 5] = [
    1.00000000000000000000e0,
    1.36812963470692954678e4,
    -1.32089234440210967447e6,
    2.50083801823357915839e7,
    -5.38695755929454629881e7,
];

/// Go's `math.Tan`.
pub fn tan(x: f64) -> f64 {
    if x == 0.0 || x.is_nan() {
        return x;
    }
    if x.is_infinite() {
        return f64::NAN;
    }
    let sign = x < 0.0;
    let (j, z) = reduce(x.abs(), true);
    let zz = z * z;
    let mut y = if zz > 1e-14 {
        // Go's z + z*(zz*(((_tanP[0]*zz)+_tanP[1])*zz+_tanP[2])/((((zz+_tanQ[1])*zz+_tanQ[2])*zz+_tanQ[3])*zz+_tanQ[4]))
        let num = zz * fma(fma(TAN_P[0], zz, TAN_P[1]), zz, TAN_P[2]);
        let den = fma(
            fma(fma(zz + TAN_Q[1], zz, TAN_Q[2]), zz, TAN_Q[3]),
            zz,
            TAN_Q[4],
        );
        fma(z, num / den, z)
    } else {
        z
    };
    if j & 2 == 2 {
        y = -1.0 / y;
    }
    if sign { -y } else { y }
}

/// Go's `mPi4`, the binary digits of 4/pi.
const M_PI4: [u64; 20] = [
    0x0000000000000001,
    0x45f306dc9c882a53,
    0xf84eafa3ea69bb81,
    0xb6c52b3278872083,
    0xfca2c757bd778ac3,
    0x6e48dc74849ba5c0,
    0x0c925dd413a32439,
    0xfc3bd63962534e7d,
    0xd1046bea5d768909,
    0xd338e04d68befc82,
    0x7323ac7306a673e9,
    0x3908bf177bf25076,
    0x3ff12fffbc0b301f,
    0xde5e2316b414da3e,
    0xda6cfd9e4f96136e,
    0x9e8c7ecd3cbfd45a,
    0xea4f758fd7cbe2f6,
    0x7a0e73ef14a525d4,
    0xd7f6bf623f1aba10,
    0xac06608df8f6d757,
];

/// Go's `trigReduce`, for `x` at least `REDUCE_THRESHOLD` and finite.
fn trig_reduce(x: f64) -> (u64, f64) {
    const PI4: f64 = PI / 4.0;
    if x < PI4 {
        return (0, x);
    }
    let mut ix = x.to_bits();
    let exp = ((ix >> SHIFT) & MASK) as i64 - BIAS - i64::from(SHIFT);
    ix &= !(MASK << SHIFT);
    ix |= 1 << SHIFT;
    let digit = ((exp + 61) / 64) as usize;
    let bitshift = ((exp + 61) % 64) as u32;
    // Go's shifts by 64 or more give 0.
    let shl = |v: u64, s: u32| v.checked_shl(s).unwrap_or(0);
    let shr = |v: u64, s: u32| v.checked_shr(s).unwrap_or(0);
    let z0 = shl(M_PI4[digit], bitshift) | shr(M_PI4[digit + 1], 64 - bitshift);
    let z1 = shl(M_PI4[digit + 1], bitshift) | shr(M_PI4[digit + 2], 64 - bitshift);
    let z2 = shl(M_PI4[digit + 2], bitshift) | shr(M_PI4[digit + 3], 64 - bitshift);
    let mul = |a: u64, b: u64| {
        let p = u128::from(a) * u128::from(b);
        ((p >> 64) as u64, p as u64)
    };
    let (z2hi, _) = mul(z2, ix);
    let (z1hi, z1lo) = mul(z1, ix);
    let z0lo = z0.wrapping_mul(ix);
    let (lo, c) = z1lo.overflowing_add(z2hi);
    let hi = z0lo.wrapping_add(z1hi).wrapping_add(u64::from(c));
    let mut j = hi >> 61;
    let mut hi = (hi << 3) | (lo >> 61);
    let lz = hi.leading_zeros();
    let e = (BIAS - (i64::from(lz) + 1)) as u64;
    hi = shl(hi, lz + 1) | shr(lo, 64 - (lz + 1));
    hi >>= 64 - SHIFT;
    hi |= e << SHIFT;
    let mut z = f64::from_bits(hi);
    if j & 1 == 1 {
        j += 1;
        j &= 7;
        z -= 1.0;
    }
    (j, z * PI4)
}

/// Go's `math.Asin`.
pub fn asin(x: f64) -> f64 {
    if x == 0.0 {
        return x;
    }
    let sign = x < 0.0;
    let x = x.abs();
    if x > 1.0 {
        return f64::NAN;
    }
    let mut temp = fma(-x, x, 1.0).sqrt();
    if x > 0.7 {
        temp = PI / 2.0 - satan(temp / x);
    } else {
        temp = satan(x / temp);
    }
    if sign { -temp } else { temp }
}

/// Go's `math.Acos`.
pub fn acos(x: f64) -> f64 {
    PI / 2.0 - asin(x)
}

/// Go's `xatan`.
fn xatan(x: f64) -> f64 {
    const P0: f64 = -8.750608600031904122785e-01;
    const P1: f64 = -1.615753718733365076637e+01;
    const P2: f64 = -7.500855792314704667340e+01;
    const P3: f64 = -1.228866684490136173410e+02;
    const P4: f64 = -6.485021904942025371773e+01;
    const Q0: f64 = 2.485846490142306297962e+01;
    const Q1: f64 = 1.650270098316988542046e+02;
    const Q2: f64 = 4.328810604912902668951e+02;
    const Q3: f64 = 4.853903996359136964868e+02;
    const Q4: f64 = 1.945506571482613964425e+02;
    let mut z = x * x;
    let num = fma(fma(fma(fma(P0, z, P1), z, P2), z, P3), z, P4);
    let den = fma(fma(fma(fma(z + Q0, z, Q1), z, Q2), z, Q3), z, Q4);
    z = z * num / den;
    fma(x, z, x)
}

/// Go's `satan`.
fn satan(x: f64) -> f64 {
    const MOREBITS: f64 = 6.123233995736765886130e-17;
    const TAN3PIO8: f64 = 2.41421356237309504880;
    if x <= 0.66 {
        return xatan(x);
    }
    if x > TAN3PIO8 {
        return PI / 2.0 - xatan(1.0 / x) + MOREBITS;
    }
    PI / 4.0 + xatan((x - 1.0) / (x + 1.0)) + 0.5 * MOREBITS
}

/// Go's `math.Atan`.
pub fn atan(x: f64) -> f64 {
    if x == 0.0 {
        return x;
    }
    if x > 0.0 { satan(x) } else { -satan(-x) }
}

/// Go's `math.Atan2`.
pub fn atan2(y: f64, x: f64) -> f64 {
    if y.is_nan() || x.is_nan() {
        return f64::NAN;
    }
    if y == 0.0 {
        if x >= 0.0 && !x.is_sign_negative() {
            return 0f64.copysign(y);
        }
        return PI.copysign(y);
    }
    if x == 0.0 {
        return (PI / 2.0).copysign(y);
    }
    if x.is_infinite() {
        if x > 0.0 {
            if y.is_infinite() {
                return (PI / 4.0).copysign(y);
            }
            return 0f64.copysign(y);
        }
        if y.is_infinite() {
            return (3.0 * PI / 4.0).copysign(y);
        }
        return PI.copysign(y);
    }
    if y.is_infinite() {
        return (PI / 2.0).copysign(y);
    }
    let q = atan(y / x);
    if x < 0.0 {
        if q <= 0.0 {
            return q + PI;
        }
        return q - PI;
    }
    q
}

/// Go's `math.Exp` on arm64 (`archExp` in `exp_arm64.s`, the method of
/// `exp` in `exp.go` with fused multiply-adds and `Ldexp` inlined).
pub fn exp(x: f64) -> f64 {
    const LN2HI: f64 = 6.93147180369123816490e-01;
    const LN2LO: f64 = 1.90821492927058770002e-10;
    const LOG2E: f64 = 1.44269504088896338700e+00;
    const OVERFLOW: f64 = 7.09782712893383973096e+02;
    const UNDERFLOW: f64 = -7.45133219101941108420e+02;
    const NEAR_ZERO: f64 = 1.0 / (1u64 << 28) as f64;
    const P1: f64 = 1.66666666666666657415e-01;
    const P2: f64 = -2.77777777770155933842e-03;
    const P3: f64 = 6.61375632143793436117e-05;
    const P4: f64 = -1.65339022054652515390e-06;
    const P5: f64 = 4.13813679705723846039e-08;
    const FRAC_MASK: u64 = 0x000f_ffff_ffff_ffff;
    if x.is_nan() {
        return x;
    }
    if x > OVERFLOW {
        return f64::INFINITY;
    }
    if x < UNDERFLOW {
        return 0.0;
    }
    if x.abs() < NEAR_ZERO {
        return 1.0 + x;
    }
    // Argument reduction, x = k*ln2 + r, |r| <= 0.5*ln2, computed as
    // r = hi - lo for extra precision.
    let k = if x < 0.0 {
        fma(LOG2E, x, -0.5)
    } else {
        fma(LOG2E, x, 0.5)
    };
    let ki = k as i64;
    let k = ki as f64;
    let hi = fma(-k, LN2HI, x);
    let lo = k * LN2LO;
    let r = hi - lo;
    let t = r * r;
    let p = fma(t, fma(t, fma(t, fma(t, P5, P4), P3), P2), P1);
    let c = fma(-t, p, r);
    let y = 1.0 - ((lo - (r * c) / (2.0 - c)) - hi);
    // The inlined Ldexp(y, k).
    let bits = y.to_bits();
    let mut e = (bits >> 52).wrapping_add(ki as u64);
    let mut m = 1.0;
    if (e as i64) < 1 {
        e = e.wrapping_add(52);
        m = 1.0 / (1u64 << 52) as f64;
    }
    m * f64::from_bits((bits & FRAC_MASK) | (e << 52))
}

/// Go's `math.Log`.
pub fn log(x: f64) -> f64 {
    const LN2HI: f64 = 6.93147180369123816490e-01;
    const LN2LO: f64 = 1.90821492927058770002e-10;
    const L1: f64 = 6.666666666666735130e-01;
    const L2: f64 = 3.999999999940941908e-01;
    const L3: f64 = 2.857142874366239149e-01;
    const L4: f64 = 2.222219843214978396e-01;
    const L5: f64 = 1.818357216161805012e-01;
    const L6: f64 = 1.531383769920937332e-01;
    const L7: f64 = 1.479819860511658591e-01;
    if x.is_nan() || x == f64::INFINITY {
        return x;
    }
    if x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return f64::NEG_INFINITY;
    }
    let (mut f1, mut ki) = frexp(x);
    if f1 < std::f64::consts::SQRT_2 / 2.0 {
        f1 *= 2.0;
        ki -= 1;
    }
    let f = f1 - 1.0;
    let k = ki as f64;
    let s = f / (2.0 + f);
    let s2 = s * s;
    let s4 = s2 * s2;
    // Go's
    //  t1 := s2 * (L1 + s4*(L3+s4*(L5+s4*L7)))
    //  t2 := s4 * (L2 + s4*(L4+s4*L6))
    //  R := t1 + t2
    //  hfsq := 0.5 * f * f
    //  return k*Ln2Hi - ((hfsq - (s*(hfsq+R) + k*Ln2Lo)) - f)
    // where each multiply feeding an add or subtract is fused, the left
    // one when both operands of an add are multiplies (as tests against
    // Go show).
    let t1_inner = fma(s4, fma(s4, fma(s4, L7, L5), L3), L1);
    let t2 = s4 * fma(s4, fma(s4, L6, L4), L2);
    let r = fma(s2, t1_inner, t2);
    let half_f = 0.5 * f;
    let a = fma(s, fma(half_f, f, r), k * LN2LO);
    let b = fma(half_f, f, -a);
    fma(k, LN2HI, -(b - f))
}

// The constants of Go's `erf.go`, from FreeBSD's `s_erf.c`:
//
// Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.
// Developed at SunPro, a Sun Microsystems, Inc. business.
// Permission to use, copy, modify, and distribute this
// software is freely granted, provided that this notice
// is preserved.
const ERX: f64 = 8.45062911510467529297e-01;
// erf in [0, 0.84375].
const EFX: f64 = 1.28379167095512586316e-01;
const EFX8: f64 = 1.02703333676410069053e+00;
const PP0: f64 = 1.28379167095512558561e-01;
const PP1: f64 = -3.25042107247001499370e-01;
const PP2: f64 = -2.84817495755985104766e-02;
const PP3: f64 = -5.77027029648944159157e-03;
const PP4: f64 = -2.37630166566501626084e-05;
const QQ1: f64 = 3.97917223959155352819e-01;
const QQ2: f64 = 6.50222499887672944485e-02;
const QQ3: f64 = 5.08130628187576562776e-03;
const QQ4: f64 = 1.32494738004321644526e-04;
const QQ5: f64 = -3.96022827877536812320e-06;
// erf in [0.84375, 1.25].
const PA0: f64 = -2.36211856075265944077e-03;
const PA1: f64 = 4.14856118683748331666e-01;
const PA2: f64 = -3.72207876035701323847e-01;
const PA3: f64 = 3.18346619901161753674e-01;
const PA4: f64 = -1.10894694282396677476e-01;
const PA5: f64 = 3.54783043256182359371e-02;
const PA6: f64 = -2.16637559486879084300e-03;
const QA1: f64 = 1.06420880400844228286e-01;
const QA2: f64 = 5.40397917702171048937e-01;
const QA3: f64 = 7.18286544141962662868e-02;
const QA4: f64 = 1.26171219808761642112e-01;
const QA5: f64 = 1.36370839120290507362e-02;
const QA6: f64 = 1.19844998467991074170e-02;
// erfc in [1.25, 1/0.35].
const RA0: f64 = -9.86494403484714822705e-03;
const RA1: f64 = -6.93858572707181764372e-01;
const RA2: f64 = -1.05586262253232909814e+01;
const RA3: f64 = -6.23753324503260060396e+01;
const RA4: f64 = -1.62396669462573470355e+02;
const RA5: f64 = -1.84605092906711035994e+02;
const RA6: f64 = -8.12874355063065934246e+01;
const RA7: f64 = -9.81432934416914548592e+00;
const SA1: f64 = 1.96512716674392571292e+01;
const SA2: f64 = 1.37657754143519042600e+02;
const SA3: f64 = 4.34565877475229228821e+02;
const SA4: f64 = 6.45387271733267880336e+02;
const SA5: f64 = 4.29008140027567833386e+02;
const SA6: f64 = 1.08635005541779435134e+02;
const SA7: f64 = 6.57024977031928170135e+00;
const SA8: f64 = -6.04244152148580987438e-02;
// erfc in [1/0.35, 28].
const RB0: f64 = -9.86494292470009928597e-03;
const RB1: f64 = -7.99283237680523006574e-01;
const RB2: f64 = -1.77579549177547519889e+01;
const RB3: f64 = -1.60636384855821916062e+02;
const RB4: f64 = -6.37566443368389627722e+02;
const RB5: f64 = -1.02509513161107724954e+03;
const RB6: f64 = -4.83519191608651397019e+02;
const SB1: f64 = 3.03380607434824582924e+01;
const SB2: f64 = 3.25792512996573918826e+02;
const SB3: f64 = 1.53672958608443695994e+03;
const SB4: f64 = 3.19985821950859553908e+03;
const SB5: f64 = 2.55305040643316442583e+03;
const SB6: f64 = 4.74528541206955367215e+02;
const SB7: f64 = -2.24409524465858183362e+01;

/// The polynomial `c[0] + y*(c[1] + y*(c[2] + ...))`, each step fused,
/// as Go's arm64 compiler evaluates it.
fn poly(y: f64, c: &[f64]) -> f64 {
    let (last, rest) = c.split_last().unwrap();
    rest.iter().rev().fold(*last, |acc, &ci| fma(y, acc, ci))
}

/// The rational approximations of `erf.go` on `[0, 0.84375)`: `r/s`
/// for `z = x*x`.
fn erf_small_ratio(z: f64) -> f64 {
    let r = poly(z, &[PP0, PP1, PP2, PP3, PP4]);
    let s = poly(z, &[1.0, QQ1, QQ2, QQ3, QQ4, QQ5]);
    r / s
}

/// `erf.go`'s `P/Q` on `[0.84375, 1.25)` for `s = |x| - 1`.
fn erf_mid_ratio(s: f64) -> f64 {
    let p = poly(s, &[PA0, PA1, PA2, PA3, PA4, PA5, PA6]);
    let q = poly(s, &[1.0, QA1, QA2, QA3, QA4, QA5, QA6]);
    p / q
}

/// `erf.go`'s `exp(-x*x - 0.5625 + R/S)`, i.e., `erfc(x)*x`, for
/// `1.25 <= x < 28`.
fn erfc_tail(x: f64) -> f64 {
    let s = 1.0 / (x * x);
    let (r, ss) = if x < 1.0 / 0.35 {
        (
            poly(s, &[RA0, RA1, RA2, RA3, RA4, RA5, RA6, RA7]),
            poly(s, &[1.0, SA1, SA2, SA3, SA4, SA5, SA6, SA7, SA8]),
        )
    } else {
        (
            poly(s, &[RB0, RB1, RB2, RB3, RB4, RB5, RB6]),
            poly(s, &[1.0, SB1, SB2, SB3, SB4, SB5, SB6, SB7]),
        )
    };
    // x with its low 32 bits cleared, so z*z is exact.
    let z = f64::from_bits(x.to_bits() & 0xffff_ffff_0000_0000);
    exp(fma(-z, z, -0.5625)) * exp(fma(z - x, z + x, r / ss))
}

/// Go's `math.Erf`, the error function.
pub fn erf(x: f64) -> f64 {
    const VERY_TINY: f64 = 2.848094538889218e-306;
    const SMALL: f64 = 1.0 / (1u64 << 28) as f64;
    if x.is_nan() {
        return f64::NAN;
    }
    if x.is_infinite() {
        return 1f64.copysign(x);
    }
    // Not abs, which would lose the sign of -0.
    let sign = x < 0.0;
    let x = if sign { -x } else { x };
    let temp = if x < 0.84375 {
        if x < SMALL {
            if x < VERY_TINY {
                0.125 * fma(EFX8, x, 8.0 * x)
            } else {
                fma(EFX, x, x)
            }
        } else {
            fma(x, erf_small_ratio(x * x), x)
        }
    } else if x < 1.25 {
        ERX + erf_mid_ratio(x - 1.0)
    } else if x >= 6.0 {
        1.0
    } else {
        1.0 - erfc_tail(x) / x
    };
    if sign { -temp } else { temp }
}

/// Go's `math.Erfc`, the complementary error function, `1 - erf(x)`
/// without the cancellation for large `x`.
pub fn erfc(x: f64) -> f64 {
    const TINY: f64 = 1.0 / (1u64 << 56) as f64;
    if x.is_nan() {
        return f64::NAN;
    }
    if x.is_infinite() {
        return if x > 0.0 { 0.0 } else { 2.0 };
    }
    let sign = x < 0.0;
    let x = x.abs();
    if x < 0.84375 {
        let temp = if x < TINY {
            x
        } else {
            let y = erf_small_ratio(x * x);
            if x < 0.25 {
                fma(x, y, x)
            } else {
                0.5 + fma(x, y, x - 0.5)
            }
        };
        return if sign { 1.0 + temp } else { 1.0 - temp };
    }
    if x < 1.25 {
        let pq = erf_mid_ratio(x - 1.0);
        return if sign { 1.0 + ERX + pq } else { 1.0 - ERX - pq };
    }
    if x < 28.0 {
        if sign && x > 6.0 {
            return 2.0;
        }
        let r = erfc_tail(x);
        return if sign { 2.0 - r / x } else { r / x };
    }
    if sign { 2.0 } else { 0.0 }
}

/// Go's `isOddInt`.
fn is_odd_int(x: f64) -> bool {
    if x.abs() >= (1u64 << 53) as f64 {
        return false;
    }
    let (xi, xf) = modf(x);
    xf == 0.0 && (xi as i64) & 1 == 1
}

/// Go's `math.Pow`.
pub fn pow(x: f64, y: f64) -> f64 {
    if y == 0.0 || x == 1.0 {
        return 1.0;
    }
    if y == 1.0 {
        return x;
    }
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    if x == 0.0 {
        if y < 0.0 {
            if x.is_sign_negative() && is_odd_int(y) {
                return f64::NEG_INFINITY;
            }
            return f64::INFINITY;
        }
        // y > 0
        if x.is_sign_negative() && is_odd_int(y) {
            return x;
        }
        return 0.0;
    }
    if y.is_infinite() {
        if x == -1.0 {
            return 1.0;
        }
        if (x.abs() < 1.0) == (y > 0.0) {
            return 0.0;
        }
        return f64::INFINITY;
    }
    if x.is_infinite() {
        if x < 0.0 {
            return pow(1.0 / x, -y);
        }
        if y < 0.0 {
            return 0.0;
        }
        return f64::INFINITY;
    }
    if y == 0.5 {
        return x.sqrt();
    }
    if y == -0.5 {
        return 1.0 / x.sqrt();
    }
    let (mut yi, mut yf) = modf(y.abs());
    if yf != 0.0 && x < 0.0 {
        return f64::NAN;
    }
    if yi >= 9.223372036854775808e18 {
        if x == -1.0 {
            return 1.0;
        }
        if (x.abs() < 1.0) == (y > 0.0) {
            return 0.0;
        }
        return f64::INFINITY;
    }
    let mut a1 = 1.0;
    let mut ae: i64 = 0;
    if yf != 0.0 {
        if yf > 0.5 {
            yf -= 1.0;
            yi += 1.0;
        }
        a1 = exp(yf * log(x));
    }
    let (mut x1, mut xe) = frexp(x);
    let mut i = yi as i64;
    while i != 0 {
        if !(-(1 << 12)..=(1 << 12)).contains(&xe) {
            ae += xe;
            break;
        }
        if i & 1 == 1 {
            a1 *= x1;
            ae += xe;
        }
        x1 *= x1;
        xe <<= 1;
        if x1 < 0.5 {
            x1 += x1;
            xe -= 1;
        }
        i >>= 1;
    }
    if y < 0.0 {
        a1 = 1.0 / a1;
        ae = -ae;
    }
    ldexp(a1, ae)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_values() {
        // From Go on the ztests' arguments.
        assert_eq!(sin(2.0), 0.9092974268256816);
        assert_eq!(asin(0.5), 0.5235987755982989);
        assert_eq!(atan(0.5), 0.4636476090008061);
        assert_eq!(atan(2.0), 1.1071487177940904);
        assert_eq!(exp(1.0), 2.718281828459045);
        assert_eq!(log(4.0), 1.3862943611198906);
        assert_eq!(pow(2.0, 0.5), 2f64.sqrt());
        assert_eq!(pow(-1.0, f64::INFINITY), 1.0);
        assert!(pow(-8.0, 1.0 / 3.0).is_nan());
        assert_eq!(pow(2.0, -1074.0), 5e-324);
        assert_eq!(pow(10.0, 308.0), 1.0000000000000006e308);
        assert!(sin(1e300).abs() <= 1.0);
        assert_eq!(sin(-0.0).to_bits(), (-0.0f64).to_bits());
        assert!(cos(f64::INFINITY).is_nan());
        assert_eq!(atan2(-0.0, -1.0), -PI);
        assert_eq!(frexp(5e-324), (0.5, -1073));
        assert_eq!(ldexp(0.5, -1073), 5e-324);
        assert_eq!(modf(-3.5), (-3.0, -0.5));
        assert_eq!(erf(1.0), 0.8427007929497149);
        assert_eq!(erf(-0.0).to_bits(), (-0.0f64).to_bits());
        assert_eq!(erf(1e-310), 1.1283791670955e-310);
        assert_eq!(erfc(10.0), 2.088487583762545e-45);
        assert_eq!(erfc(27.0), 5.23705e-319);
        assert_eq!(erfc(-0.5), 1.5204998778130465);
    }
}
