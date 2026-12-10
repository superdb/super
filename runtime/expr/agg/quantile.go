package agg

import (
	"errors"
	"math"
	"slices"

	"github.com/superdb/super"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/runtime/expr/cast"
	"github.com/superdb/super/vector"
)

// quantile computes the exact q-quantile of the numeric values of each group
// by keeping every value, interpolating linearly between the two nearest
// values as DuckDB's quantile_cont and numpy's default method do.  median is
// quantile with q of 0.5.
type quantile struct {
	q    float64
	vals [][]float64
}

var _ expr.AggFunc = (*quantile)(nil)

func newQuantile(q float64) *quantile {
	return &quantile{q: q}
}

// quantileParam returns the quantile given by val, which must be a number
// from 0 to 1.
func quantileParam(val super.Value) (float64, error) {
	err := errors.New("quantile: second argument must be a number from 0 to 1")
	if !val.IsValid() {
		return 0, err
	}
	val = val.Under()
	if val.IsNull() {
		return 0, err
	}
	var q float64
	switch id := val.Type().ID(); {
	case id <= super.IDUint64:
		q = float64(val.Uint())
	case id >= super.IDInt8 && id <= super.IDInt64:
		q = float64(val.Int())
	case super.IsFloat(id):
		q = val.Float()
	default:
		return 0, err
	}
	if math.IsNaN(q) || q < 0 || q > 1 {
		return 0, err
	}
	return q, nil
}

func (q *quantile) Resize(n uint32) {
	q.vals = extend(q.vals, n)
}

func (q *quantile) Consume(groups []uint32, vec vector.Any) {
	vec = vector.Under(vec)
	if !super.IsNumber(vec.Type().ID()) {
		return
	}
	vec = cast.To(nil, vec, super.TypeFloat64)
	switch vec := vec.(type) {
	case *vector.Const:
		v := vec.Any.(*vector.Float).Values[0]
		for _, g := range groups {
			q.vals[g] = append(q.vals[g], v)
		}
	case *vector.Dict:
		vals := vec.Any.(*vector.Float).Values
		for slot, g := range groups {
			q.vals[g] = append(q.vals[g], vals[vec.Index[slot]])
		}
	case *vector.View:
		vals := vec.Any.(*vector.Float).Values
		for slot, g := range groups {
			q.vals[g] = append(q.vals[g], vals[vec.Index[slot]])
		}
	case *vector.Float:
		for slot, g := range groups {
			q.vals[g] = append(q.vals[g], vec.Values[slot])
		}
	default:
		panic(vec)
	}
}

func (q *quantile) Result(*super.Context) vector.Any {
	out := make([]float64, 0, len(q.vals))
	var nulls []uint32
	for g, vals := range q.vals {
		if len(vals) == 0 {
			nulls = append(nulls, uint32(g))
			continue
		}
		out = append(out, quantileOf(vals, q.q))
	}
	return combineNulls(vector.NewFloat(super.TypeFloat64, out), nulls, uint32(len(q.vals)))
}

// quantileOf sorts vals and returns their q-quantile.
func quantileOf(vals []float64, q float64) float64 {
	slices.SortFunc(vals, func(a, b float64) int {
		// Order NaN last so it affects only the top quantiles.
		switch {
		case math.IsNaN(a):
			if math.IsNaN(b) {
				return 0
			}
			return 1
		case math.IsNaN(b):
			return -1
		}
		if a < b {
			return -1
		}
		if a > b {
			return 1
		}
		return 0
	})
	pos := q * float64(len(vals)-1)
	lo := int(math.Floor(pos))
	hi := int(math.Ceil(pos))
	if lo == hi || vals[lo] == vals[hi] {
		// Checking equality avoids Inf-Inf yielding NaN for two
		// infinite values.
		return vals[lo]
	}
	return vals[lo] + (pos-float64(lo))*(vals[hi]-vals[lo])
}

// ConsumeAsPartial consumes the arrays of values produced by ResultAsPartial.
func (q *quantile) ConsumeAsPartial(groups []uint32, partial vector.Any) {
	if partial.Kind() == vector.KindNull {
		return
	}
	q.Consume(expandContainer(groups, partial))
}

// ResultAsPartial returns an array of each group's values since an exact
// quantile can't be computed from a summary of each partition.
func (q *quantile) ResultAsPartial(sctx *super.Context) vector.Any {
	var offsets []uint32
	var vals []float64
	offsets = append(offsets, 0)
	for _, v := range q.vals {
		vals = append(vals, v...)
		offsets = append(offsets, uint32(len(vals)))
	}
	typ := sctx.LookupTypeArray(super.TypeFloat64)
	return vector.NewArray(typ, offsets, vector.NewFloat(super.TypeFloat64, vals))
}
