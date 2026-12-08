package op

import (
	"context"

	"github.com/RoaringBitmap/roaring/v2"
	"github.com/superdb/super"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vio"
)

// ExprSwitch routes each value to the first case whose value equals the
// value's switch expression, as the == operator compares them, except that a
// value whose type can't be compared with a case's doesn't match it rather
// than causing an error, and a null matches a case of a null.
type ExprSwitch struct {
	sctx   *super.Context
	expr   expr.Evaluator
	defuse *expr.SuperDefuse
	eq     *expr.Compare
	router *router

	cases        []exprCase
	caseIndexes  map[*route][]uint32
	defaultRoute *route
	noneRoute    *route
	nullRoute    *route
}

// An exprCase is a case other than a none or null case.
type exprCase struct {
	val   vector.Any // the case value as a vector of length one
	route *route
}

func NewExprSwitch(ctx context.Context, sctx *super.Context, parent vio.Puller, e expr.Evaluator) *ExprSwitch {
	s := &ExprSwitch{
		sctx:        sctx,
		expr:        e,
		defuse:      expr.NewSuperDefuse(sctx),
		eq:          expr.NewLenientCompare(sctx, "=="),
		caseIndexes: map[*route][]uint32{},
	}
	s.router = newRouter(ctx, s, parent)
	return s
}

// AddCase adds a case for val, or the default case if val is nil.
func (s *ExprSwitch) AddCase(val *super.Value) vio.Puller {
	r := s.router.addRoute()
	if val == nil {
		s.defaultRoute = r
		return r
	}
	// A case's value is unwrapped as values are (see forward), so a case
	// of a some matches its payload as a some value does.
	v := val.Under()
	if isNone(v) {
		// Any none, an option's or not, matches a case of a none, as
		// none equals only none.  Only the first such case receives them.
		if s.noneRoute == nil {
			s.noneRoute = r
		}
		return r
	}
	v = v.Unwrap().Under()
	if v.IsNull() {
		// Unlike with ==, under which null equals nothing, a null
		// matches a case of a null (as with SQL's IS NOT DISTINCT
		// FROM).  Only the first such case receives them.
		if s.nullRoute == nil {
			s.nullRoute = r
		}
		return r
	}
	s.cases = append(s.cases, exprCase{vector.NewConstFromValue(s.sctx, v, 1).Any, r})
	return r
}

func (s *ExprSwitch) forward(vec vector.Any) bool {
	if vec.Len() == 0 {
		return true
	}
	defer clear(s.caseIndexes)
	// Super values (e.g., fused elements of an unnested array) are
	// defused, options are unwrapped to match cases of their payloads,
	// and unions are ripped to match cases of their underlying values.
	exprVec := vector.Apply(vector.ApplyRipUnions, func(vecs ...vector.Any) vector.Any {
		return vecs[0]
	}, expr.UnwrapOptions(s.defuse.Eval(s.expr.Eval(vec))))
	n := exprVec.Len()
	// Options have been unwrapped, so each none is in a vector.None, each
	// null in a vector of kind null, and each error in a vector of kind
	// error, which is exprVec or one of its values if it's a
	// vector.Dynamic.  None of these equals any other case under ==, so
	// they're routed without comparing: a none or null to its own case
	// and otherwise to the default route.
	skip := roaring.New()   // values not to compare with the cases
	routed := roaring.New() // values routed to a case
	if d, ok := exprVec.(*vector.Dynamic); ok {
		special := make([]bool, len(d.Values))
		routes := make([]*route, len(d.Values))
		var hasSpecial bool
		for tag, vec := range d.Values {
			routes[tag], special[tag] = s.specialRoute(vec)
			hasSpecial = hasSpecial || special[tag]
		}
		if hasSpecial {
			for i, tag := range d.Tags {
				if special[tag] {
					skip.Add(uint32(i))
					if r := routes[tag]; r != nil {
						s.caseIndexes[r] = append(s.caseIndexes[r], uint32(i))
						routed.Add(uint32(i))
					}
				}
			}
		}
	} else if r, ok := s.specialRoute(exprVec); ok {
		skip.AddRange(0, uint64(n))
		if r != nil {
			s.caseIndexes[r] = allIndex(n)
			routed.AddRange(0, uint64(n))
		}
	}
	// A value goes to the first case it equals, and to the default route
	// if it equals none of them.
	for _, c := range s.cases {
		if skip.GetCardinality() == uint64(n) {
			break
		}
		eq := vector.Apply(vector.ApplyRipUnions, func(vecs ...vector.Any) vector.Any {
			return s.eq.Compare(vecs[0], vecs[1])
		}, exprVec, vector.NewConst(c.val, n))
		trues, _ := expr.BoolMask(eq)
		trues.AndNot(skip)
		if trues.IsEmpty() {
			continue
		}
		skip.Or(trues)
		routed.Or(trues)
		s.caseIndexes[c.route] = trues.ToArray()
	}
	if s.defaultRoute != nil && routed.GetCardinality() < uint64(n) {
		routed.Flip(0, uint64(n))
		s.caseIndexes[s.defaultRoute] = routed.ToArray()
	}
	for route, index := range s.caseIndexes {
		if !route.send(vector.Pick(vec, index), nil) {
			return false
		}
	}
	return true
}

// specialRoute returns true if vec is a vector of nones, nulls, or errors,
// along with the route of the none or null case for its values, which is
// nil if there's no such case.
func (s *ExprSwitch) specialRoute(vec vector.Any) (*route, bool) {
	if vec == nil {
		return nil, false
	}
	switch vec.Kind() {
	case vector.KindNone:
		return s.noneRoute, true
	case vector.KindNull:
		return s.nullRoute, true
	case vector.KindError:
		return nil, true
	}
	return nil, false
}

func allIndex(n uint32) []uint32 {
	index := make([]uint32, n)
	for i := range index {
		index[i] = uint32(i)
	}
	return index
}

// isNone reports whether val is a none, either an option's or not.
func isNone(val super.Value) bool {
	return super.TypeUnder(val.Type()) == super.TypeNone || val.IsNone()
}
