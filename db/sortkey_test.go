package db

import (
	"testing"

	"github.com/stretchr/testify/require"
	"github.com/superdb/super"
	"github.com/superdb/super/db/tables"
	"github.com/superdb/super/order"
	"github.com/superdb/super/pkg/field"
	samexpr "github.com/superdb/super/runtime/sam/expr"
	"github.com/superdb/super/sup"
	"github.com/superdb/super/vector"
)

// TestSortComparator checks that a table's sort order, including for values
// without the sort key, is the order of the row-based comparator with which
// tables were previously written so older objects merge correctly.
func TestSortComparator(t *testing.T) {
	sctx := super.NewContext()
	var vals []super.Value
	for _, s := range []string{
		"{a:1}", "{b:2}", "{a:null}", `{a:"x"}`, "{a:some(3)}", "{a:none::int64}",
		"{a:{c:1}}", "{a:[1]}", "1", `"s"`, "{a:2}", "{a:1.5}", "{a:{c:2},b:1}",
	} {
		val, err := sup.ParseValue(sctx, s)
		require.NoError(t, err, s)
		vals = append(vals, val)
	}
	b := vector.NewDynamicValueBuilder()
	for _, val := range vals {
		b.Write(val)
	}
	vec := b.Build(sctx)
	for _, path := range []field.Path{{"a"}, {"a", "c"}} {
		for _, o := range []order.Which{order.Asc, order.Desc} {
			table := &Table{Config: tables.Config{SortKeys: order.SortKeys{order.NewSortKey(o, path)}}}
			cmp := SortComparator(sctx, table)
			keys := cmp.Eval(vec)
			sam := samexpr.NewComparator(samexpr.NewSortExpr(samexpr.NewDottedExpr(sctx, path), o, o.NullsMax(true)))
			for i, a := range vals {
				for j, c := range vals {
					expected := sign(sam.Compare(a, c))
					actual := sign(cmp.Compare(keys, uint32(i), keys, uint32(j)))
					require.Equal(t, expected, actual, "%s vs %s path %s order %s", sup.FormatValue(a), sup.FormatValue(c), path, o)
				}
			}
		}
	}
}

func sign(i int) int {
	switch {
	case i < 0:
		return -1
	case i > 0:
		return 1
	}
	return 0
}
