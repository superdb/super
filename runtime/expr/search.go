package expr

import (
	"net/netip"

	"github.com/superdb/super"
	"github.com/superdb/super/vector"
)

// search is true for values containing a string that m matches, looking into
// records, arrays, sets, maps, errors, and options.  For a search term, term
// tests the values that aren't strings.
type search struct {
	sctx *super.Context
	m    StringMatcher
	term *termValue
	e    Evaluator
}

// NewSearch returns an Evaluator for searching the values of e for strings
// that m matches.
func NewSearch(sctx *super.Context, m StringMatcher, e Evaluator) Evaluator {
	return &search{sctx: sctx, m: m, e: e}
}

// NewTermSearch returns an Evaluator for searching the values of e for a
// search term whose text is text and whose value is val, which isn't a string:
// it matches strings containing text (ignoring case), IP addresses in val if
// val is a network, and values equal to val.
func NewTermSearch(sctx *super.Context, text string, val super.Value, e Evaluator) Evaluator {
	term := &termValue{
		sctx: sctx,
		val:  val,
		eq:   NewLenientCompare(super.NewContext() /* XXX */, "=="),
	}
	if val.Type().ID() == super.IDNet {
		term.net = super.DecodeNet(val.Bytes())
	}
	return &search{sctx: sctx, m: NewContainsFoldMatcher(text), term: term, e: e}
}

// termValue tests values that aren't strings for a search term.
type termValue struct {
	sctx *super.Context
	val  super.Value
	net  netip.Prefix
	eq   *Compare
}

func (t *termValue) match(vec vector.Any) vector.Any {
	if t.net.IsValid() && vec.Kind() == vector.KindIP {
		out := vector.NewFalse(vec.Len())
		for i := range vec.Len() {
			if t.net.Contains(vector.IPValue(vec, i)) {
				out.Set(i)
			}
		}
		return out
	}
	if t.val.IsNull() {
		return vector.NewNull(vec.Len())
	}
	return t.eq.eval(vec, vector.NewConstFromValue(t.sctx, t.val, vec.Len()))
}

// Eval searches the result of s.e.  Errors, nulls, nones, and missings that
// s.e itself produces are caught here, type by type, rather than searched.
// Values nested inside the result are data to search (see eval).
func (s *search) Eval(this vector.Any) vector.Any {
	return vector.Apply(vector.ApplyRipSupers|vector.ApplyRipUnions, func(vecs ...vector.Any) vector.Any {
		if out, ok := Catch(s.sctx, CatchAll & ^CatchOption, vecs[0], "search"); ok {
			return out
		}
		return s.applyEval(vecs[0])
	}, s.e.Eval(this))
}

func (s *search) applyEval(vec vector.Any) vector.Any {
	return vector.Apply(vector.ApplyRipSupers|vector.ApplyRipUnions|vector.ApplyRipOptions, s.eval, vec)
}

func (s *search) eval(vecs ...vector.Any) vector.Any {
	vec := vector.Under(vecs[0])
	// Search doesn't defuse so we need to check for missings (and of course
	// none never matches a search).
	if k := vec.Kind(); k == vector.KindMissing || k == vector.KindNone {
		return vector.NewFalse(vec.Len())
	}
	typ := vec.Type()
	if typ.Kind() == super.PrimitiveKind {
		switch {
		case typ.ID() == super.IDString:
			return matchStrings(s.m, vec)
		case s.term != nil:
			return s.term.match(vec)
		}
		return vector.NewFalse(vec.Len())
	}
	n := vec.Len()
	vec, index := vector.UnwrapViewOrConst(vec)
	switch vec := vec.(type) {
	case *vector.Record:
		out := vector.NewFalse(n)
		for _, f := range vec.Fields {
			if index != nil {
				f = vector.Pick(f, index)
			}
			vec2 := s.applyEval(f)
			if vec2.Kind() != vector.KindNull {
				out = vector.Or(out, FlattenBool(vec2))
			}
		}
		return out
	case *vector.Array:
		return s.evalForList(vec.Values, vec.Offsets, index, n)
	case *vector.Set:
		return s.evalForList(vec.Values, vec.Offsets, index, n)
	case *vector.Map:
		return vector.Or(s.evalForList(vec.Keys, vec.Offsets, index, n),
			s.evalForList(vec.Values, vec.Offsets, index, n))
	case *vector.Error:
		return s.applyEval(vec.Vals)
	case *vector.Enum:
		return vector.NewFalse(n)
	case *vector.Option:
		if none, ok := vec.Any.(*vector.None); ok {
			return vector.NewFalse(none.Len())
		}
		return s.applyEval(vec.Any)
	}
	panic(vector.Format(vec))
}

// evalForList searches the elements of a list vector (array, set, or map keys
// or values) once and returns, for each list, whether any of its elements
// matched.  index, if not nil, picks the lists from offsets.
func (s *search) evalForList(vec vector.Any, offsets, index []uint32, length uint32) *vector.Bool {
	inner := FlattenBool(s.applyEval(vec))
	out := vector.NewFalse(length)
	for j := range length {
		idx := j
		if index != nil {
			idx = index[j]
		}
		for k := offsets[idx]; k < offsets[idx+1]; k++ {
			if inner.IsSet(k) {
				out.Set(j)
				break
			}
		}
	}
	return out
}
