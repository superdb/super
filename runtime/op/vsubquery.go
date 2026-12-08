package op

import (
	"github.com/superdb/super"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vbuild"
)

// SubqueryStage is a stateless operator in the body of a VectorSubquery.
// Map returns the values the operator outputs for the values of vec along
// with, for each output slot, the slot of vec it came from.  A nil index
// means output slot k came from slot k of vec.  A nil output means there
// are no values.  Map must preserve the order of the values of vec in that
// the values from a slot of vec are in their order of output and the values
// from slot j come before those from slot k for j < k.
type SubqueryStage interface {
	Map(vec vector.Any) (vector.Any, []uint32)
}

// SegmentedAggregator computes a keyless aggregation separately for each of
// n segments.  Slot k of vec is in segment rids[k], and the result has one
// slot per segment, including segments with no values, in segment order.
type SegmentedAggregator interface {
	Eval(vec vector.Any, rids []uint32, n uint32) vector.Any
}

// SubqueryStep is a step in the body of a VectorSubquery: either a stateless
// operator (Stage) or a keyless aggregation (Agg).
type SubqueryStep struct {
	Stage SubqueryStage
	Agg   SegmentedAggregator
}

// VectorSubquery is a correlated subquery that is evaluated a vector at a
// time instead of a slot at a time like Subquery.  Its body is a sequence of
// stateless operators and keyless aggregations (e.g., an array subquery ends
// with a collect aggregation).  It evaluates the body on all slots of the
// input at once while tracking which input slot (its rid) each value came
// from and computes each aggregation by rid, as if each slot were the
// entire input of its own instance of the body.  It thus has the same
// semantics as Subquery: the result for a slot is the single value the body
// produced for it, null (if sql is true) or none if it produced none, and an
// error if it produced more than one.
type VectorSubquery struct {
	sctx  *super.Context
	sql   bool
	steps []SubqueryStep
	depth int
}

func NewVectorSubquery(sctx *super.Context, sql bool, steps []SubqueryStep) *VectorSubquery {
	return &VectorSubquery{
		sctx:  sctx,
		sql:   sql,
		steps: steps,
	}
}

func (v *VectorSubquery) Eval(this vector.Any) vector.Any {
	n := this.Len()
	if n == 0 {
		// Return what Subquery returns for an empty vector.  This also
		// ends a recursion (e.g., a recursive function whose subquery is
		// evaluated on the empty set of values that recurse).
		return vbuild.NewDynamicBuilder().Build()
	}
	// The body may call a recursive function that evaluates this
	// subquery again before we're done, which is fine since we keep no
	// state across calls but the depth of recursion.
	v.depth++
	defer func() {
		v.depth--
	}()
	if v.depth > 10000 {
		return vector.NewWrappedError(v.sctx, "subquery recursion depth exceeded", this)
	}
	// Slot k of vec came from slot rids[k] of this, or from slot k if
	// rids is nil.  A nil vec means there are no values.
	vec := this
	var rids []uint32
	for _, step := range v.steps {
		if step.Agg != nil {
			// An aggregation produces a value for every rid, even
			// those with no values.
			if vec != nil && rids == nil {
				rids = identityIndex(vec.Len())
			}
			vec, rids = step.Agg.Eval(vec, rids, n), nil
			continue
		}
		if vec == nil {
			continue
		}
		var index []uint32
		if vec, index = step.Stage.Map(vec); vec == nil {
			rids = nil
			continue
		}
		rids = composeIndex(rids, index)
	}
	return v.assemble(vec, rids, n)
}

// assemble returns the result of the subquery for each of the n input slots
// given the values the body produced, vec, and their rids.
func (v *VectorSubquery) assemble(vec vector.Any, rids []uint32, n uint32) vector.Any {
	if vec == nil {
		return v.empty(n)
	}
	if rids == nil {
		// Each slot produced exactly one value.
		return vec
	}
	counts := make([]uint32, n)
	slots := make([]uint32, n)
	for slot, rid := range rids {
		counts[rid]++
		slots[rid] = uint32(slot)
	}
	const (
		tagValue = iota
		tagEmpty
		tagMulti
	)
	tags := make([]uint32, n)
	var index []uint32
	var nempty, nmulti uint32
	for rid, count := range counts {
		switch {
		case count == 1:
			tags[rid] = tagValue
			index = append(index, slots[rid])
		case count == 0:
			tags[rid] = tagEmpty
			nempty++
		default:
			tags[rid] = tagMulti
			nmulti++
		}
	}
	if len(index) == int(n) {
		return vector.Pick(vec, index)
	}
	vals := make([]vector.Any, 3)
	if len(index) > 0 {
		vals[tagValue] = vector.Pick(vec, index)
	}
	if nempty > 0 {
		vals[tagEmpty] = v.empty(nempty)
	}
	if nmulti > 0 {
		vals[tagMulti] = vector.NewStringError(v.sctx, "query expression produced multiple values (consider [subquery])", nmulti)
	}
	// Renumber the tags so the dynamic has no nil values.
	var renum [3]uint32
	var out []vector.Any
	for tag, val := range vals {
		if val != nil {
			renum[tag] = uint32(len(out))
			out = append(out, val)
		}
	}
	if len(out) == 1 {
		return out[0]
	}
	for k, tag := range tags {
		tags[k] = renum[tag]
	}
	return vector.Stitch(vector.NewDynamic(tags, out))
}

// empty returns the result for n slots for which the body produced no values.
func (v *VectorSubquery) empty(n uint32) vector.Any {
	if v.sql {
		return vector.NewNull(n)
	}
	return vector.NewNone(n)
}

// composeIndex returns the composition of index a with index b (i.e., the
// index c with c[k] = a[b[k]]), where a nil index is the identity.
func composeIndex(a, b []uint32) []uint32 {
	if a == nil {
		return b
	}
	if b == nil {
		return a
	}
	c := make([]uint32, len(b))
	for k, slot := range b {
		c[k] = a[slot]
	}
	return c
}

func identityIndex(n uint32) []uint32 {
	index := make([]uint32, n)
	for k := range index {
		index[k] = uint32(k)
	}
	return index
}
