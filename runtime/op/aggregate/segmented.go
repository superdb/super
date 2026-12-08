package aggregate

import (
	"github.com/superdb/super"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/vector"
)

// Segmented computes a keyless aggregation separately for each segment of
// its input, as a scalar aggregate would for each segment as its entire
// input.  It's used to evaluate the aggregate in the body of a correlated
// subquery for many input values at once, where each segment holds the
// values from one input value.
type Segmented struct {
	sctx    *super.Context
	aggs    []*expr.Aggregator
	builder *vector.RecordBuilder
}

func NewSegmented(sctx *super.Context, aggs []*expr.Aggregator, aggNames []field.Path) (*Segmented, error) {
	builder, err := vector.NewRecordBuilder(sctx, aggNames)
	if err != nil {
		return nil, err
	}
	return &Segmented{sctx: sctx, aggs: aggs, builder: builder}, nil
}

// Eval implements op.SegmentedAggregator.  vec may be nil, in which case
// every segment is empty.  A segment with no values gets the result of
// aggregating no values (e.g., zero for count), as for a scalar aggregate.
func (s *Segmented) Eval(vec vector.Any, rids []uint32, n uint32) vector.Any {
	funcs := make([]expr.AggFunc, 0, len(s.aggs))
	for _, agg := range s.aggs {
		f := agg.Pattern()
		f.Resize(n)
		funcs = append(funcs, f)
	}
	if vec != nil && vec.Len() > 0 {
		groups := make([]uint64, len(rids))
		for k, rid := range rids {
			groups[k] = uint64(rid)
		}
		args := []vector.Any{vector.NewUint(super.TypeUint32, groups)}
		for _, agg := range s.aggs {
			args = append(args, agg.Eval(vec))
		}
		// The rids go through Apply with the values so they stay aligned
		// with the values' slots when Apply rips unions and supers.
		var ids []uint32
		vector.Apply(vector.ApplyRipUnions|vector.ApplyRipSupers, func(args ...vector.Any) vector.Any {
			m := args[0].Len()
			if m == 0 {
				return vector.NewNull(0)
			}
			ids = ids[:0]
			for slot := range m {
				ids = append(ids, uint32(vector.UintValue(args[0], slot)))
			}
			for k, f := range funcs {
				f.Consume(ids, args[k+1])
			}
			return vector.NewNull(m)
		}, args...)
	}
	results := make([]vector.Any, 0, len(funcs))
	for _, f := range funcs {
		results = append(results, f.Result(s.sctx))
	}
	// Since aggs can return dynamic values, use Apply to create records.
	return vector.Apply(vector.ApplyNone, func(vecs ...vector.Any) vector.Any {
		return s.builder.New(vecs)
	}, results...)
}
