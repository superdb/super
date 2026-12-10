package agg

import (
	"fmt"

	"github.com/superdb/super"
	"github.com/superdb/super/runtime/expr"
)

// IsAggFunc reports whether name is an aggregate function.
func IsAggFunc(name string) bool {
	if NumParams(name) > 0 {
		return true
	}
	_, err := NewPattern(nil, name, false, true)
	return err == nil
}

// NumParams returns the number of constant parameters that follow the
// argument of aggregate function op, as q does in quantile(x, q).
func NumParams(op string) int {
	if op == "quantile" {
		return 1
	}
	return 0
}

// CheckParams returns an error if params aren't valid constant parameters
// for aggregate function op.
func CheckParams(op string, params []super.Value) error {
	n := NumParams(op)
	if len(params) < n {
		return fmt.Errorf("%s: requires %d arguments", op, n+1)
	}
	if len(params) > n {
		return fmt.Errorf("%s: too many arguments", op)
	}
	if op == "quantile" {
		_, err := quantileParam(params[0])
		return err
	}
	return nil
}

// NewPattern returns a pattern for aggregate function op.  params holds
// the values of its constant parameters (see NumParams).
func NewPattern(sctx *super.Context, op string, distinct, hasarg bool, params ...super.Value) (expr.AggPattern, error) {
	needarg := true
	var pattern expr.AggPattern
	switch op {
	case "count":
		needarg = false
		pattern = func() expr.AggFunc {
			return &count{}
		}
	case "any":
		pattern = func() expr.AggFunc {
			return NewAny()
		}
	case "avg":
		pattern = func() expr.AggFunc {
			return &avg{}
		}
	case "median":
		pattern = func() expr.AggFunc {
			return newQuantile(0.5)
		}
	case "quantile":
		if err := CheckParams(op, params); err != nil {
			return nil, err
		}
		q, _ := quantileParam(params[0])
		pattern = func() expr.AggFunc {
			return newQuantile(q)
		}
	case "array_agg":
		pattern = func() expr.AggFunc {
			return newArrayAgg(sctx)
		}
	case "fuse":
		pattern = func() expr.AggFunc {
			return newFuse(sctx, false)
		}
	case "dcount":
		pattern = func() expr.AggFunc {
			return newDCount()
		}
	case "superfuse":
		pattern = func() expr.AggFunc {
			return newFuse(sctx, true)
		}
	case "sum":
		pattern = func() expr.AggFunc {
			return newSum()
		}
	case "min":
		pattern = func() expr.AggFunc {
			return newMin()
		}
	case "max":
		pattern = func() expr.AggFunc {
			return newMax()
		}
	case "union":
		pattern = func() expr.AggFunc {
			return newUnion()
		}
	case "collect":
		pattern = func() expr.AggFunc {
			return newCollect(sctx)
		}
	case "collect_map":
		pattern = func() expr.AggFunc {
			return newCollectMap()
		}
	case "and":
		pattern = func() expr.AggFunc {
			return newAnd()
		}
	case "or":
		pattern = func() expr.AggFunc {
			return newOr()
		}
	default:
		return nil, fmt.Errorf("unknown aggregation function: %s", op)
	}
	if err := CheckParams(op, params); err != nil {
		return nil, err
	}
	if needarg && !hasarg {
		return nil, fmt.Errorf("%s: argument required", op)
	}
	if distinct {
		switch op {
		case "array_agg", "avg", "collect", "count", "sum":
			// Distinct affects only these functions.
			return func() expr.AggFunc {
				return newDistinct(pattern())
			}, nil
		}
	}
	return pattern, nil
}

func pick[E any](s []E, index []uint32) []E {
	if index == nil {
		return s
	}
	out := make([]E, len(index))
	for i, k := range index {
		out[i] = s[k]
	}
	return out
}
