package op

import (
	"fmt"
	"math/rand"
	"slices"
	"testing"

	"github.com/stretchr/testify/require"
	"github.com/superdb/super"
	"github.com/superdb/super/order"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/runtime/expr"
	samexpr "github.com/superdb/super/runtime/sam/expr"
	"github.com/superdb/super/sbuf"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/sup"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vio"
)

// TestTop checks that Top returns the first limit values as a stable sort
// would for values with many equal keys of several types, received in
// vectors of varied lengths.
func TestTop(t *testing.T) {
	sctx := super.NewContext()
	r := rand.New(rand.NewSource(1))
	var vals []super.Value
	for i := range 2000 {
		var k string
		switch r.Intn(10) {
		case 0:
			k = "null"
		case 1:
			k = fmt.Sprintf(`"s%d"`, r.Intn(10))
		default:
			k = fmt.Sprint(r.Intn(100))
		}
		val, err := sup.ParseValue(sctx, fmt.Sprintf("{k:%s,seq:%d}", k, i))
		require.NoError(t, err)
		vals = append(vals, val)
	}
	for _, limit := range []int{1, 2, 7, 100, 999, 5000} {
		for _, o := range []order.Which{order.Asc, order.Desc} {
			for _, nulls := range []order.Nulls{order.NullsFirst, order.NullsLast} {
				t.Run(fmt.Sprintf("limit=%d,%s,%s", limit, o, nulls), func(t *testing.T) {
					samKey := samexpr.NewDottedExpr(sctx, field.Path{"k"})
					cmp := samexpr.NewComparator(samexpr.NewSortExpr(samKey, o, nulls)).Compare
					expected := slices.Clone(vals)
					slices.SortStableFunc(expected, cmp)
					expected = expected[:min(limit, len(expected))]

					var vecs []vector.Any
					for rest := vals; len(rest) > 0; {
						n := min(1+r.Intn(50), len(rest))
						vecs = append(vecs, sbuf.Dematerialize(sctx, rest[:n]...))
						rest = rest[n:]
					}
					key := expr.NewDottedExpr(sctx, field.NewChain("k"))
					top := NewTop(sctx, vio.NewPuller(vecs...), limit, []expr.SortExpr{expr.NewSortExpr(key, o, nulls)}, false)
					require.Equal(t, formatValues(expected), formatValues(pullValues(t, top)))
				})
			}
		}
	}
}

func pullValues(t *testing.T, p vio.Puller) []super.Value {
	var vals []super.Value
	var b scode.Builder
	for {
		vec, err := p.Pull(false)
		require.NoError(t, err)
		if vec == nil {
			return vals
		}
		for i := range vec.Len() {
			vals = append(vals, vector.ValueAt(&b, vec, i).Copy())
		}
	}
}

func formatValues(vals []super.Value) []string {
	var out []string
	for _, val := range vals {
		out = append(out, sup.FormatValue(val))
	}
	return out
}
