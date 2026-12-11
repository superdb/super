package expr

import (
	"github.com/superdb/super"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/vector"
)

type Noneish struct {
	lhs Evaluator
	rhs Evaluator
}

func NewNoneish(lhs, rhs Evaluator) *Noneish {
	return &Noneish{lhs, rhs}
}

func (i *Noneish) Eval(this vector.Any) vector.Any {
	return i.apply(i.lhs.Eval(this), i.rhs.Eval(this))
}

// apply evaluates lhs ?? rhs, ripping lhs's anonymous unions (and super
// values) into their members but not its named unions (see evalNamedUnion),
// which vector.ApplyRipUnions would rip too.
func (i *Noneish) apply(lhs, rhs vector.Any) vector.Any {
	return vector.Apply(vector.ApplyRipSupers, func(vecs ...vector.Any) vector.Any {
		lhs, rhs := vecs[0], vecs[1]
		if isNamedUnion(lhs.Type()) {
			return i.evalNamedUnion(lhs, rhs)
		}
		if union, ok := vector.Under(lhs).(*vector.Union); ok {
			return i.apply(union.Dynamic(), rhs)
		}
		return i.eval(lhs, rhs)
	}, lhs, vector.AddNoRip(rhs))
}

func (i *Noneish) eval(vecs ...vector.Any) vector.Any {
	lhs := vecs[0]
	rhs := vecs[1]
	k := vector.Under(lhs).Kind()
	if k == vector.KindNull || k == vector.KindNone {
		return rhs
	}
	if k == vector.KindOption {
		return vector.UnderOption(lhs).Coaelesce(rhs)
	}
	return lhs
}

// evalNamedUnion evaluates lhs ?? rhs where lhs has a named union type.  As
// for an anonymous union, a null, none, or option member of the union is
// replaced (or, for an option some, unwrapped) as above, but the other values
// of lhs are returned with their named type (rather than the types of their
// union members as when the union is ripped).
func (i *Noneish) evalNamedUnion(lhs, rhs vector.Any) vector.Any {
	keep, change := noneishSlots(lhs)
	if len(change) == 0 {
		return lhs
	}
	changed := vector.Apply(vector.ApplyRipUnions|vector.ApplyRipSupers, i.eval, vector.Pick(lhs, change), vector.AddNoRip(vector.Pick(rhs, change)))
	if len(keep) == 0 {
		return changed
	}
	return vector.Combine(vector.Pick(lhs, keep), change, changed)
}

// noneishSlots returns the slots of lhs, a vector of a named union type, whose
// values ?? returns as is and the slots of the others, i.e., the values of
// null, none, and option members of the union.
func noneishSlots(lhs vector.Any) ([]uint32, []uint32) {
	var keep, change []uint32
	if union, ok := vector.Under(lhs).(*vector.Union); ok {
		// Whether a value is returned as is depends only on its member.
		members := union.Values()
		isNoneish := make([]bool, len(members))
		for k, member := range members {
			isNoneish[k] = isNoneishType(member.Type())
		}
		for slot, tag := range union.Tags() {
			if isNoneish[tag] {
				change = append(change, uint32(slot))
			} else {
				keep = append(keep, uint32(slot))
			}
		}
		return keep, change
	}
	var b scode.Builder
	for slot := range lhs.Len() {
		val := vector.ValueAt(&b, lhs, slot).DeunionIntoNameds()
		if isNoneishType(val.Type()) {
			change = append(change, slot)
		} else {
			keep = append(keep, slot)
		}
	}
	return keep, change
}

func isNoneishType(typ super.Type) bool {
	switch super.TypeUnder(typ).(type) {
	case *super.TypeOfNull, *super.TypeOfNone, *super.TypeOption:
		return true
	}
	return false
}

func isNamedUnion(typ super.Type) bool {
	named, ok := typ.(*super.TypeNamed)
	if !ok {
		return false
	}
	_, ok = super.TypeUnder(named).(*super.TypeUnion)
	return ok
}
