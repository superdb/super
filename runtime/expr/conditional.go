package expr

import (
	"github.com/RoaringBitmap/roaring/v2"
	"github.com/superdb/super"
	"github.com/superdb/super/vector"
)

type conditional struct {
	sctx      *super.Context
	defuse    *SuperDefuse
	predicate Evaluator
	thenExpr  Evaluator
	elseExpr  Evaluator
}

func NewConditional(sctx *super.Context, predicate, thenExpr, elseExpr Evaluator) Evaluator {
	return &conditional{
		sctx:      sctx,
		defuse:    NewSuperDefuse(sctx),
		predicate: predicate,
		thenExpr:  thenExpr,
		elseExpr:  elseExpr,
	}
}

func (c *conditional) Eval(this vector.Any) vector.Any {
	return vector.Apply(vector.ApplyRipUnions, c.eval, c.defuse.Eval(c.predicate.Eval(this)), &vector.NoRip{Any: this})
}

func (c *conditional) eval(vecs ...vector.Any) vector.Any {
	predVec, thisVec := vecs[0], vecs[1]
	switch predVec.Kind() {
	case vector.KindBool:
	case vector.KindNull:
		return c.elseExpr.Eval(thisVec)
	case vector.KindError:
		return predVec
	default:
		return vector.NewWrappedError(c.sctx, "?-operator: bool predicate required", predVec)
	}
	var elseIndex []uint32
	switch predVec := vector.Under(predVec).(type) {
	case *vector.Const:
		if vector.BoolValue(predVec, 0) {
			return c.thenExpr.Eval(thisVec)
		}
		return c.elseExpr.Eval(thisVec)
	case *vector.Bool:
		if predVec.IsZero() {
			return c.elseExpr.Eval(thisVec)
		}
		for i := range predVec.Len() {
			if !predVec.IsSet(i) {
				elseIndex = append(elseIndex, i)
			}
		}
	default:
		for i := range predVec.Len() {
			if !vector.BoolValue(predVec, i) {
				elseIndex = append(elseIndex, i)
			}
		}
	}
	if n := len(elseIndex); n == 0 {
		return c.thenExpr.Eval(thisVec)
	} else if n == int(thisVec.Len()) {
		return c.elseExpr.Eval(thisVec)
	}
	// Evaluate each expression on just the necessary slots.
	thenVec := c.thenExpr.Eval(vector.ReversePick(thisVec, elseIndex))
	elseVec := c.elseExpr.Eval(vector.Pick(thisVec, elseIndex))
	return vector.Combine(thenVec, elseIndex, elseVec)
}

// BoolMask returns the slots of mask that are true and the slots that are errors.
func BoolMask(mask vector.Any) (*roaring.Bitmap, *roaring.Bitmap) {
	mask = vector.Apply(vector.ApplyRipSupers|vector.ApplyRipUnions, func(vecs ...vector.Any) vector.Any {
		return vecs[0]
	}, mask)
	bools := roaring.New()
	errs := roaring.New()
	if dynamic, ok := mask.(*vector.Dynamic); ok {
		reverse := dynamic.ReverseTagMap()
		for i, val := range dynamic.Values {
			boolMaskRidx(reverse[i], bools, errs, val)
		}
	} else {
		boolMaskRidx(nil, bools, errs, mask)
	}
	return bools, errs
}

func boolMaskRidx(ridx []uint32, bools, errs *roaring.Bitmap, vec vector.Any) {
	if vec.Kind() == vector.KindError {
		if ridx != nil {
			errs.AddMany(ridx)
		} else {
			errs.AddRange(0, uint64(vec.Len()))
		}
		return
	}
	switch vec := vector.Under(vec).(type) {
	case *vector.Const:
		if super.TypeUnder(vec.Type()) != super.TypeBool || !vector.BoolValue(vec, 0) {
			return
		}
		if ridx != nil {
			bools.AddMany(ridx)
		} else {
			bools.AddRange(0, uint64(vec.Len()))
		}
	case *vector.Bool:
		trues := vec.Bits
		if ridx != nil {
			for i, idx := range ridx {
				if trues.IsSetDirect(uint32(i)) {
					bools.Add(idx)
				}
			}
		} else {
			bools.Or(roaring.FromDense(trues.GetBits(), true))
		}
	}
}
