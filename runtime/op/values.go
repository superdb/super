package op

import (
	"github.com/superdb/super"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vio"
)

type Values struct {
	sctx   *super.Context
	parent vio.Puller
	exprs  []expr.Evaluator
}

var _ vio.Puller = (*Values)(nil)

// NewValues returns a Values that outputs the values of exprs.  Plain none
// values are dropped (see dropPlainNones).
func NewValues(sctx *super.Context, parent vio.Puller, exprs []expr.Evaluator) *Values {
	return &Values{
		sctx:   sctx,
		parent: parent,
		exprs:  exprs,
	}
}

func (v *Values) Pull(done bool) (vector.Any, error) {
	for {
		val, err := v.parent.Pull(done)
		if val == nil {
			return nil, err
		}
		vals := make([]vector.Any, 0, len(v.exprs))
		for _, e := range v.exprs {
			vals = append(vals, e.Eval(val))
		}
		var out vector.Any
		switch len(vals) {
		case 0:
			continue
		case 1:
			out = vals[0]
		default:
			out = interleave(vals)
		}
		if out = dropPlainNones(out); out != nil {
			return out, nil
		}
	}
}

func interleave(vals []vector.Any) vector.Any {
	if len(vals) < 2 {
		panic("interleave requires two or more vals")
	}
	n := vals[0].Len()
	nvals := uint32(len(vals))
	tags := make([]uint32, n*nvals)
	for k := uint32(0); k < n*nvals; k++ {
		tags[k] = k % nvals

	}
	return vector.Stitch(vector.NewDynamic(tags, vals))
}

// Map implements SubqueryStage.
func (v *Values) Map(vec vector.Any) (vector.Any, []uint32) {
	var out vector.Any
	var index []uint32
	switch len(v.exprs) {
	case 0:
		return nil, nil
	case 1:
		out = v.exprs[0].Eval(vec)
	default:
		vals := make([]vector.Any, 0, len(v.exprs))
		for _, e := range v.exprs {
			vals = append(vals, e.Eval(vec))
		}
		out = interleave(vals)
		// Slot k of the interleaved values comes from slot k/len(vals)
		// of vec.
		nvals := uint32(len(vals))
		index = make([]uint32, out.Len())
		for k := range index {
			index[k] = uint32(k) / nvals
		}
	}
	out, kept := dropPlainNonesIndex(out)
	if out == nil {
		return nil, nil
	}
	return out, composeIndex(index, kept)
}
