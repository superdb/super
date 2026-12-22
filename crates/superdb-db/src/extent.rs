//! Spans of values in a sort order, which bound the values of a data
//! object and the range a scan reads.
//!
//! Go: `runtime/sam/expr/extent/span.go`.  Go's `Span` is an interface
//! whose only implementation is `Generic`; here [`Span`] is that one
//! implementation.  Go's comparator for spans is `expr.NewValueCompareFn`
//! (`runtime/sam/expr/sort.go`), which is [`ValueCompare`].

use std::cmp::Ordering;
use std::fmt;

use superdb::{Context, Value};
use superdb_dag::{Nulls, Which};
use superdb_runtime::expr::function::math::compare::compare_values;

/// Compares whole values in a sort order with nulls first or last (Go's
/// `expr.NewValueCompareFn`, a `Comparator` with the one sort key
/// `this`).  Values of different types compare as Go's `CompareValues`
/// compares them: numbers by value, other values by type and then value.
#[derive(Clone)]
pub struct ValueCompare {
    order: Which,
    nulls_max: bool,
    sctx: Context,
}

impl ValueCompare {
    /// Go's `NewValueCompareFn(o, n)`.
    pub fn new(order: Which, nulls: Nulls) -> ValueCompare {
        // Go's SortExpr.nullsMax.
        let nulls_max = matches!(
            (order, nulls),
            (Which::Asc, Nulls::Last) | (Which::Desc, Nulls::First)
        );
        ValueCompare {
            order,
            nulls_max,
            sctx: Context::new(),
        }
    }

    /// The comparator Go's spans and listers use for `order`:
    /// `NewValueCompareFn(o, o.NullsMax(true))`, where null is the
    /// greatest value, so it's last ascending and first descending.
    pub fn nulls_max(order: Which) -> ValueCompare {
        // Go's Which.NullsMax(true).
        let nulls = match order {
            Which::Asc => Nulls::Last,
            Which::Desc => Nulls::First,
        };
        ValueCompare::new(order, nulls)
    }

    /// Compares `a` and `b` (Go's `Comparator.Compare`).
    pub fn compare(&self, a: &Value, b: &Value) -> Ordering {
        let (a, b) = match self.order {
            Which::Asc => (a, b),
            Which::Desc => (b, a),
        };
        let (ta, ba) = self.typed(a);
        let (tb, bb) = self.typed(b);
        compare_values((&ta, &ba), (&tb, &bb), self.nulls_max).cmp(&0)
    }

    fn typed(&self, mut v: &Value) -> (superdb::Type, Vec<u8>) {
        // Go's Value.Under derefs a super value.
        while let Value::Super(_, inner, _) = v {
            v = inner;
        }
        // A value that has no type (a record with duplicate fields) or
        // can't be encoded can't come from a BSUP file; compare it as
        // null rather than fail.
        let typ = v.try_typ(&self.sctx).unwrap_or(superdb::Type::NULL);
        let mut body = Vec::new();
        if typ != superdb::Type::NULL && v.encode_body(&mut body).is_err() {
            return (superdb::Type::NULL, Vec::new());
        }
        (typ, body)
    }
}

/// The closed interval [first, last] of values, where first is before or
/// equal to last in the span's order (Go's `extent.Generic`).
#[derive(Clone)]
pub struct Span {
    first: Value,
    last: Value,
    cmp: ValueCompare,
}

impl Span {
    /// Go's `NewGeneric`: the span from `lower` to `upper` in the order of
    /// `cmp`, in whichever order they're given.
    pub fn new(lower: Value, upper: Value, cmp: ValueCompare) -> Span {
        let (first, last) = if cmp.compare(&lower, &upper) == Ordering::Greater {
            (upper, lower)
        } else {
            (lower, upper)
        };
        Span { first, last, cmp }
    }

    /// Go's `NewGenericFromOrder`: the span from `first` to `last` in
    /// `order` with nulls last.
    pub fn from_order(first: Value, last: Value, order: Which) -> Span {
        Span::new(first, last, ValueCompare::nulls_max(order))
    }

    /// Go's `First`.
    pub fn first(&self) -> &Value {
        &self.first
    }

    /// Go's `Last`.
    pub fn last(&self) -> &Value {
        &self.last
    }

    /// Go's `In`: whether `val` is in the span.
    pub fn contains(&self, val: &Value) -> bool {
        self.cmp.compare(val, &self.first) != Ordering::Less
            && self.cmp.compare(val, &self.last) != Ordering::Greater
    }

    /// Go's `After`: whether `val` is after the span.
    pub fn after(&self, val: &Value) -> bool {
        self.cmp.compare(val, &self.last) == Ordering::Greater
    }

    /// Go's `Before`: whether `val` is before the span.
    pub fn before(&self, val: &Value) -> bool {
        self.cmp.compare(val, &self.first) == Ordering::Less
    }

    /// Go's `Overlaps`: whether the span from `first` to `last` overlaps
    /// this one.
    pub fn overlaps_range(&self, first: &Value, last: &Value) -> bool {
        if self.cmp.compare(first, &self.first) != Ordering::Less {
            return self.cmp.compare(first, &self.last) != Ordering::Greater;
        }
        self.cmp.compare(last, &self.first) != Ordering::Less
    }

    /// Go's `Crop`: narrows the span to its intersection with `s`,
    /// returning whether the intersection is not empty.
    pub fn crop(&mut self, s: &Span) -> bool {
        if self.cmp.compare(s.first(), &self.first) == Ordering::Greater {
            self.first = s.first().clone();
        }
        if self.cmp.compare(s.last(), &self.last) == Ordering::Less {
            self.last = s.last().clone();
        }
        self.cmp.compare(&self.first, &self.last) != Ordering::Greater
    }

    /// Go's `Extend`: widens the span to include `val`.
    pub fn extend(&mut self, val: &Value) {
        if self.cmp.compare(val, &self.first) == Ordering::Less {
            self.first = val.clone();
        } else if self.cmp.compare(val, &self.last) == Ordering::Greater {
            self.last = val.clone();
        }
    }
}

/// Go's `Format` (and `Generic.String`): `first <sup> last <sup>`.
impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "first {} last {}",
            superdb::sup::format_value(&self.first),
            superdb::sup::format_value(&self.last)
        )
    }
}

/// Go's `extent.Overlaps`: whether spans `a` and `b` overlap, in `b`'s
/// order.
pub fn overlaps(a: &Span, b: &Span) -> bool {
    !b.before(a.last()) && !b.after(a.first())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn i(v: i64) -> Value {
        Value::Int64(v)
    }

    #[test]
    fn new_orders_bounds() {
        let s = Span::from_order(i(5), i(1), Which::Asc);
        assert_eq!(s.to_string(), "first 1 last 5");
        let s = Span::from_order(i(1), i(5), Which::Desc);
        assert_eq!(s.to_string(), "first 5 last 1");
    }

    #[test]
    fn in_before_after() {
        for order in [Which::Asc, Which::Desc] {
            let s = Span::from_order(i(1), i(5), order);
            assert!(s.contains(&i(1)) && s.contains(&i(3)) && s.contains(&i(5)));
            assert!(!s.contains(&i(0)) && !s.contains(&i(6)));
            let (lo, hi) = (i(0), i(6));
            let (before, after) = match order {
                Which::Asc => (&lo, &hi),
                Which::Desc => (&hi, &lo),
            };
            assert!(s.before(before) && !s.after(before));
            assert!(s.after(after) && !s.before(after));
        }
    }

    #[test]
    fn overlap() {
        let s = Span::from_order(i(3), i(6), Which::Asc);
        let cases = [
            ((0, 2), false),
            ((0, 3), true),
            ((4, 5), true),
            ((6, 9), true),
            ((7, 9), false),
            ((0, 9), true),
        ];
        for ((a, b), want) in cases {
            assert_eq!(s.overlaps_range(&i(a), &i(b)), want, "{a}-{b}");
            let o = Span::from_order(i(a), i(b), Which::Asc);
            assert_eq!(overlaps(&o, &s), want, "{a}-{b}");
            assert_eq!(overlaps(&s, &o), want, "{a}-{b}");
        }
        // The same in descending order.
        let s = Span::from_order(i(6), i(3), Which::Desc);
        for ((a, b), want) in cases {
            let o = Span::from_order(i(b), i(a), Which::Desc);
            assert_eq!(overlaps(&o, &s), want, "{a}-{b}");
        }
    }

    #[test]
    fn crop_and_extend() {
        let mut s = Span::from_order(i(1), i(10), Which::Asc);
        assert!(s.crop(&Span::from_order(i(4), i(20), Which::Asc)));
        assert_eq!(s.to_string(), "first 4 last 10");
        assert!(!s.crop(&Span::from_order(i(11), i(12), Which::Asc)));
        let mut s = Span::from_order(i(3), i(3), Which::Asc);
        s.extend(&i(7));
        s.extend(&i(-1));
        s.extend(&i(5));
        assert_eq!(s.to_string(), "first -1 last 7");
    }

    #[test]
    fn mixed_types_and_nulls() {
        // Numbers compare by value whatever their types, null is the
        // greatest value (so last ascending and first descending, as in
        // Go), and other types order by type.
        let asc = ValueCompare::nulls_max(Which::Asc);
        assert_eq!(
            asc.compare(&Value::Uint8(2), &Value::Float64(1.5)),
            Ordering::Greater
        );
        assert_eq!(
            asc.compare(&Value::Int64(-1), &Value::Uint64(0)),
            Ordering::Less
        );
        assert_eq!(asc.compare(&Value::Null, &i(1)), Ordering::Greater);
        let desc = ValueCompare::nulls_max(Which::Desc);
        assert_eq!(desc.compare(&Value::Null, &i(1)), Ordering::Less);
        assert_eq!(desc.compare(&i(2), &i(1)), Ordering::Less);
        assert_eq!(
            asc.compare(&Value::String("a".into()), &i(1)),
            superdb::compare_types(&superdb::Type::STRING, &superdb::Type::INT64)
        );
        // A super value compares by the value in it.
        let sctx = Context::new();
        let sup = superdb::marshal(&sctx, &i(4)).unwrap();
        assert!(matches!(sup, Value::Super(..)));
        assert_eq!(asc.compare(&sup, &i(4)), Ordering::Equal);
        assert_eq!(asc.compare(&sup, &Value::Float64(4.5)), Ordering::Less);
    }
}
