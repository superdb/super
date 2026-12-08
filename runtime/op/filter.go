package op

import (
	"github.com/superdb/super"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vio"
)

type Filter struct {
	sctx   *super.Context
	parent vio.Puller
	expr   expr.Evaluator
}

func NewFilter(sctx *super.Context, parent vio.Puller, expr expr.Evaluator) *Filter {
	return &Filter{sctx, parent, expr}
}

func (f *Filter) Pull(done bool) (vector.Any, error) {
	for {
		vec, err := f.parent.Pull(done)
		if vec == nil || err != nil {
			return nil, err
		}
		if masked, ok := applyMask(vec, f.expr.Eval(vec)); ok {
			return masked, nil
		}
	}
}

// applyMask applies the mask vector mask to vec.  Elements of mask that are not
// Boolean are considered false.
func applyMask(vec, mask vector.Any) (vector.Any, bool) {
	// errors are ignored for filters
	b, _ := expr.BoolMask(mask)
	if b.IsEmpty() {
		return nil, false
	}
	if b.GetCardinality() == uint64(mask.Len()) {
		return vec, true
	}
	return vector.Pick(vec, b.ToArray()), true
}

// Map implements SubqueryStage.
func (f *Filter) Map(vec vector.Any) (vector.Any, []uint32) {
	b, _ := expr.BoolMask(f.expr.Eval(vec))
	if b.IsEmpty() {
		return nil, nil
	}
	if b.GetCardinality() == uint64(vec.Len()) {
		return vec, nil
	}
	index := b.ToArray()
	return vector.Pick(vec, index), index
}
