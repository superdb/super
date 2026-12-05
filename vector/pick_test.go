package vector

import (
	"testing"

	"github.com/stretchr/testify/require"
	"github.com/superdb/super"
	"github.com/superdb/super/sup"
)

func TestPickDynamicOmitsUnpickedValues(t *testing.T) {
	s := NewStringEmpty(0)
	s.Append("a")
	s.Append("b")
	f := NewFloat(super.TypeFloat64, []float64{1.5})
	d := NewDynamic([]uint32{0, 1, 2, 0, 1}, []Any{NewInt(super.TypeInt64, []int64{1, 2}), s, f})
	vec := Pick(d, []uint32{4, 2, 0})
	require.Len(t, vec.(*Dynamic).Values, 3)
	var out []string
	for slot := range vec.Len() {
		out = append(out, sup.FormatValue(ValueAt(nil, vec, slot)))
	}
	require.Equal(t, []string{`"b"`, "1.5", "1"}, out)
	vec = Pick(d, []uint32{3, 0})
	require.Len(t, vec.(*Dynamic).Values, 1)
	require.Equal(t, []uint32{0, 0}, vec.(*Dynamic).Tags)
	require.Equal(t, "2", sup.FormatValue(ValueAt(nil, vec, 0)))
	require.Equal(t, "1", sup.FormatValue(ValueAt(nil, vec, 1)))
}
