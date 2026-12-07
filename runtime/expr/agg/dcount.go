package agg

import (
	"fmt"

	"github.com/axiomhq/hyperloglog"
	"github.com/superdb/super"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/vector"
)

// dcount uses hyperloglog to approximate the count of unique values for
// a field.
type dcount struct {
	sketches []*hyperloglog.Sketch
}

func newDCount() *dcount {
	return &dcount{}
}

func (d *dcount) Resize(n uint32) {
	for range n - uint32(len(d.sketches)) {
		d.sketches = append(d.sketches, hyperloglog.New())
	}
}

func (d *dcount) Consume(groups []uint32, vec vector.Any) {
	switch vec.Kind() {
	case vector.KindNull, vector.KindNone:
		// Nulls aren't counted, and nones are skipped as by other
		// aggregate functions (e.g., those a filter clause gives).
		return
	case vector.KindOption:
		// An option counts as its payload, as == compares them (and as
		// group keys are), so some(1) and 1 are one distinct value, and
		// its none is skipped like any none.
		d.Consume(groups, vector.UnderOption(vec).Any)
		return
	}
	if u, ok := vec.(*vector.Union); ok {
		// An option's payload can be a union, which is counted by
		// its elemental values, as other unions are.
		vec = u.Dynamic()
	}
	if dynamic, ok := vec.(*vector.Dynamic); ok {
		// An option's payload can mix somes with its none.
		for tag, slots := range dynamic.ReverseTagMap() {
			if len(slots) > 0 {
				d.Consume(pick(groups, slots), dynamic.Values[tag])
			}
		}
		return
	}
	// append type id to vals so we get a unique count where the bytes are same
	// but the super.Type is different.
	scratch := super.AppendInt(nil, int64(vec.Type().ID()))
	n := len(scratch)
	var b scode.Builder
	for slot, g := range groups {
		b.Truncate()
		vec.Serialize(&b, uint32(slot))
		if vb := b.Bytes().Body(); vb != nil {
			scratch = append(scratch[:n], vb...)
			d.sketches[g].Insert(scratch)
		}
	}
}

func (d *dcount) Result(*super.Context) vector.Any {
	counts := make([]int64, len(d.sketches))
	for g, sketch := range d.sketches {
		counts[g] = int64(sketch.Estimate())
	}
	return vector.NewInt(super.TypeInt64, counts)
}

func (d *dcount) ConsumeAsPartial(groups []uint32, partial vector.Any) {
	vec, index := vector.UnwrapView(partial)
	bytes, ok := vec.(*vector.Bytes)
	if !ok {
		panic("dcount: invalid partial")
	}
	for slot, g := range groups {
		if index != nil {
			slot = int(index[slot])
		}
		var s hyperloglog.Sketch
		if err := s.UnmarshalBinary(bytes.Value(uint32(slot))); err != nil {
			panic(fmt.Errorf("dcount: unmarshaling partial: %w", err))
		}
		d.sketches[g].Merge(&s)
	}
}

func (d *dcount) ResultAsPartial(sctx *super.Context) vector.Any {
	table := vector.NewBytesTableEmpty(uint32(len(d.sketches)))
	for _, sketch := range d.sketches {
		b, err := sketch.MarshalBinary()
		if err != nil {
			panic(fmt.Errorf("dcount: marshaling partial: %w", err))
		}
		table.Append(b)
	}
	return vector.NewBytes(table)
}
