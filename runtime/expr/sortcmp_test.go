package expr

import (
	"math/rand"
	"testing"

	"github.com/stretchr/testify/require"
	"github.com/superdb/super"
	"github.com/superdb/super/order"
	samexpr "github.com/superdb/super/runtime/sam/expr"
	"github.com/superdb/super/sup"
	"github.com/superdb/super/vector"
)

// TestComparatorMatchesSam checks that Comparator orders values as
// samexpr.Comparator does.
func TestComparatorMatchesSam(t *testing.T) {
	sctx := super.NewContext()
	var vals []super.Value
	for _, s := range []string{
		"null", "0", "1", "-1", "2", "1::uint8", "2::uint64",
		"18446744073709551615", "-9223372036854775808", "1.5", "-0.5", "NaN",
		"+Inf", "-Inf", "1.::float32", "1970-01-01T00:00:01Z", "1s", "-2s",
		`""`, `"a"`, `"b"`, `"ab"`, "0x", "0x01", "0x0102", "true", "false",
		"1.2.3.4", "::1", `{a:1}`, `{a:2}`, `{b:"x"}`, "[1,2]", "[1]", "[]",
		`1::(int64|string)`,
		`"z"::(int64|string)`, "error(1)", `error("x")`, "<int64>", "<string>",
	} {
		val, err := sup.ParseValue(sctx, s)
		require.NoError(t, err, s)
		vals = append(vals, val)
	}
	myint, err := sctx.LookupTypeNamed("myint", super.TypeInt64)
	require.NoError(t, err)
	mystr, err := sctx.LookupTypeNamed("mystr", super.TypeString)
	require.NoError(t, err)
	vals = append(vals,
		super.NewValue(myint, super.EncodeInt(1)),
		super.NewValue(myint, super.EncodeInt(2)),
		super.NewValue(mystr, super.EncodeString("x")),
	)
	r := rand.New(rand.NewSource(1))
	for _, o := range []order.Which{order.Asc, order.Desc} {
		for _, nullsMax := range []bool{false, true} {
			nulls := o.NullsMax(nullsMax)
			sam := samexpr.NewComparator(samexpr.NewSortExpr(&samexpr.This{}, o, nulls))
			vec := NewComparator(NewSortExpr(&This{}, o, nulls))
			// Check the values in one vector and, shuffled, in two
			// vectors built separately so the parts differ.
			b := vector.NewDynamicValueBuilder()
			for _, val := range vals {
				b.Write(val)
			}
			keys := vec.Eval(b.Build(sctx))
			perm := r.Perm(len(vals))
			var shuffled []super.Value
			b = vector.NewDynamicValueBuilder()
			for _, k := range perm {
				b.Write(vals[k])
				shuffled = append(shuffled, vals[k])
			}
			keys2 := vec.Eval(b.Build(sctx))
			if o == order.Desc && nullsMax {
				// Also check the shuffled values as a view of the
				// unshuffled vector.
				b = vector.NewDynamicValueBuilder()
				for _, val := range vals {
					b.Write(val)
				}
				index := make([]uint32, len(perm))
				for i, k := range perm {
					index[i] = uint32(k)
				}
				keys2 = vec.Eval(vector.Pick(b.Build(sctx), index))
			}
			for i, a := range vals {
				for j, c := range shuffled {
					expected := sign(sam.Compare(a, c))
					actual := sign(vec.Compare(keys, uint32(i), keys2, uint32(j)))
					require.Equal(t, expected, actual, "%s vs %s order %s nulls %s", sup.FormatValue(a), sup.FormatValue(c), o, nulls)
				}
			}
		}
	}
}

// TestComparatorConst checks that Comparator handles constant vectors.
func TestComparatorConst(t *testing.T) {
	sctx := super.NewContext()
	c := NewComparator(NewSortExpr(&This{}, order.Asc, order.NullsLast))
	for _, s := range []string{"1", `"a"`, "1.5", "null", "{a:1}"} {
		val, err := sup.ParseValue(sctx, s)
		require.NoError(t, err)
		keys := c.Eval(vector.NewConstFromValue(sctx, val, 3))
		b := vector.NewDynamicValueBuilder()
		b.Write(val)
		other := c.Eval(b.Build(sctx))
		for i := range uint32(3) {
			require.Equal(t, 0, c.Compare(keys, i, other, 0), s)
			require.Equal(t, s, sup.FormatValue(keys.Value(0, i)))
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
