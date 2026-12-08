package expr

import (
	"bytes"
	"slices"

	"github.com/superdb/super"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vbuild"
)

type mapCall struct {
	sctx   *super.Context
	expr   Evaluator
	lambda Evaluator
}

func NewMapCall(sctx *super.Context, e, lambda Evaluator) Evaluator {
	return &mapCall{sctx: sctx, expr: e, lambda: lambda}
}

func (m *mapCall) Eval(in vector.Any) vector.Any {
	return vector.Apply(vector.ApplyRipUnions|vector.ApplyRipSupers, m.eval, m.expr.Eval(in))
}

func (m *mapCall) eval(vecs ...vector.Any) vector.Any {
	if vec, ok := CatchFirst(m.sctx, CatchAll, vecs, "map"); ok {
		return vec
	}
	vec, index := vector.UnwrapViewOrConst(vector.Under(vecs[0]))
	inner, offsets, ok := elements(vec)
	if !ok {
		return vector.NewWrappedError(m.sctx, "map: expected array or set value", vecs[0])
	}
	inner = m.lambda.Eval(inner)
	if d, ok := inner.(*vector.Dynamic); ok {
		inner = vbuild.MergeSameTypesInDynamic(vector.FlattenUnions(d))
		if d, ok := inner.(*vector.Dynamic); ok {
			inner = vector.NewUnionFromDynamic(m.sctx, d)
		}
	}
	var out vector.Any
	switch vec := vec.(type) {
	case *vector.Array:
		typ := m.sctx.LookupTypeArray(inner.Type())
		out = vector.NewArray(typ, offsets, inner)
	case *vector.Set:
		typ := m.sctx.LookupTypeSet(inner.Type())
		offsets, inner = normalizeSets(offsets, inner)
		out = vector.NewSet(typ, offsets, inner)
	default:
		panic(vec)
	}
	if index != nil {
		out = vector.Pick(out, index)
	}
	return out
}

func elements(vec vector.Any) (vector.Any, []uint32, bool) {
	switch vec := vec.(type) {
	case *vector.Array:
		return vec.Values, vec.Offsets, true
	case *vector.Set:
		return vec.Values, vec.Offsets, true
	default:
		return nil, nil, false
	}
}

// normalizeSets sorts the elements of each set and removes duplicates, as
// super.NormalizeSet does for a single set value.
func normalizeSets(offsets []uint32, inner vector.Any) ([]uint32, vector.Any) {
	newOffsets := make([]uint32, 1, len(offsets))
	index := make([]uint32, 0, inner.Len())
	var b scode.Builder
	var starts []int
	var order []uint32
	var base uint32
	elem := func(off uint32) []byte {
		k := off - base
		return b.Bytes()[starts[k]:starts[k+1]]
	}
	cmp := func(x, y uint32) int {
		return bytes.Compare(elem(x), elem(y))
	}
	for i := range len(offsets) - 1 {
		base = offsets[i]
		b.Truncate()
		starts = starts[:0]
		order = order[:0]
		for off := offsets[i]; off < offsets[i+1]; off++ {
			starts = append(starts, len(b.Bytes()))
			inner.Serialize(&b, off)
			order = append(order, off)
		}
		starts = append(starts, len(b.Bytes()))
		slices.SortFunc(order, cmp)
		for k, off := range order {
			if k > 0 && cmp(off, order[k-1]) == 0 {
				continue
			}
			index = append(index, off)
		}
		newOffsets = append(newOffsets, uint32(len(index)))
	}
	return newOffsets, vector.Pick(inner, index)
}
