package op_test

import (
	"context"
	"fmt"
	"testing"

	"github.com/stretchr/testify/require"
	"github.com/superdb/super"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/runtime/expr/agg"
	"github.com/superdb/super/runtime/op"
	"github.com/superdb/super/runtime/op/aggregate"
	"github.com/superdb/super/vector"
)

// The body of the subqueries below is "unnest this | <agg>(this) | values
// this.<agg>" if agg isn't empty and otherwise "unnest this".

func newVectorSubquery(t testing.TB, sctx *super.Context, aggName string) expr.Evaluator {
	steps := []op.SubqueryStep{{Stage: op.NewUnnest(sctx, nil, &expr.This{}, "")}}
	if aggName == "" {
		return op.NewVectorSubquery(sctx, false, steps)
	}
	aggs, names := newAggs(t, sctx, aggName)
	segmented, err := aggregate.NewSegmented(sctx, aggs, names)
	require.NoError(t, err)
	steps = append(steps,
		op.SubqueryStep{Agg: segmented},
		op.SubqueryStep{Stage: op.NewValues(sctx, nil, []expr.Evaluator{expr.NewDottedExpr(sctx, field.NewChain(aggName))})},
	)
	return op.NewVectorSubquery(sctx, false, steps)
}

func newPerRowSubquery(t testing.TB, sctx *super.Context, aggName string) expr.Evaluator {
	sq := op.NewSubquery(context.Background(), sctx, false, nil)
	unnest := op.NewUnnest(sctx, sq, &expr.This{}, "")
	if aggName == "" {
		sq.SetBody(unnest)
		return sq
	}
	aggs, names := newAggs(t, sctx, aggName)
	scalar, err := aggregate.NewScalar(unnest, sctx, aggs, names, nil, false, false)
	require.NoError(t, err)
	sq.SetBody(op.NewValues(sctx, scalar, []expr.Evaluator{expr.NewDottedExpr(sctx, field.NewChain(aggName))}))
	return sq
}

func newAggs(t testing.TB, sctx *super.Context, name string) ([]*expr.Aggregator, []field.Path) {
	var arg expr.Evaluator
	if name != "count" {
		arg = &expr.This{}
	}
	pattern, err := agg.NewPattern(sctx, name, false, arg != nil)
	require.NoError(t, err)
	a, err := expr.NewAggregator(name, false, arg, nil, pattern)
	require.NoError(t, err)
	return []*expr.Aggregator{a}, []field.Path{{name}}
}

// newArrays returns a vector of arrays of int64 with the given lengths whose
// elements are 0, 1, 2, ...
func newArrays(sctx *super.Context, lens []int) vector.Any {
	offsets := []uint32{0}
	var vals []int64
	for _, n := range lens {
		for range n {
			vals = append(vals, int64(len(vals)))
		}
		offsets = append(offsets, uint32(len(vals)))
	}
	typ := sctx.LookupTypeArray(super.TypeInt64)
	return vector.NewArray(typ, offsets, vector.NewInt(super.TypeInt64, vals))
}

// TestVectorSubquery checks that a VectorSubquery gives the same results as
// a Subquery, including for slots that produce no values (where count is
// zero and collect is an empty array) or, without an aggregation, more than
// one value.
func TestVectorSubquery(t *testing.T) {
	lens := []int{3, 0, 1, 2, 0, 1}
	for _, aggName := range []string{"", "count", "collect", "sum"} {
		t.Run(fmt.Sprintf("agg=%q", aggName), func(t *testing.T) {
			sctx := super.NewContext()
			this := newArrays(sctx, lens)
			expected := vector.FormatValues(newPerRowSubquery(t, sctx, aggName).Eval(this))
			actual := vector.FormatValues(newVectorSubquery(t, sctx, aggName).Eval(this))
			require.Equal(t, expected, actual)
		})
	}
	sctx := super.NewContext()
	this := newArrays(sctx, lens)
	require.Equal(t, "3, 0, 1, 2, 0, 1", vector.FormatValues(newVectorSubquery(t, sctx, "count").Eval(this)))
	require.Equal(t, "[0,1,2], [], [3], [4,5], [], [6]", vector.FormatValues(newVectorSubquery(t, sctx, "collect").Eval(this)))
}

func BenchmarkSubquery(b *testing.B) {
	lens := make([]int, 1000)
	for k := range lens {
		lens[k] = k % 8
	}
	for _, aggName := range []string{"count", "collect"} {
		for _, mode := range []string{"per-row", "vector"} {
			b.Run(aggName+"/"+mode, func(b *testing.B) {
				sctx := super.NewContext()
				this := newArrays(sctx, lens)
				var e expr.Evaluator
				if mode == "vector" {
					e = newVectorSubquery(b, sctx, aggName)
				} else {
					e = newPerRowSubquery(b, sctx, aggName)
				}
				b.ResetTimer()
				for range b.N {
					e.Eval(this)
				}
			})
		}
	}
}
