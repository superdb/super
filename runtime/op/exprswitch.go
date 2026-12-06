package op

import (
	"context"

	"github.com/superdb/super"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vio"
)

type ExprSwitch struct {
	expr   expr.Evaluator
	defuse *expr.SuperDefuse
	router *router

	builder      scode.Builder
	cases        map[string]*route
	caseIndexes  map[*route][]uint32
	defaultRoute *route
	noneRoute    *route
}

func NewExprSwitch(ctx context.Context, sctx *super.Context, parent vio.Puller, e expr.Evaluator) *ExprSwitch {
	s := &ExprSwitch{
		expr:        e,
		defuse:      expr.NewSuperDefuse(sctx),
		cases:       map[string]*route{},
		caseIndexes: map[*route][]uint32{},
	}
	s.router = newRouter(ctx, s, parent)
	return s
}

func (s *ExprSwitch) AddCase(val *super.Value) vio.Puller {
	r := s.router.addRoute()
	switch {
	case val == nil:
		s.defaultRoute = r
	case isNone(*val):
		// Any none, an option's or not, matches a case of a none, as
		// none equals only none (see forward).
		if s.noneRoute == nil {
			s.noneRoute = r
		}
	default:
		if super.IsOptionType(val.Type()) {
			// A case of a some matches its payload, as a some value
			// does (see forward).
			unwrapped := val.Unwrap()
			val = &unwrapped
		}
		// Only the first of cases that match the same values (e.g.,
		// case 1 and case some(1)) receives them.
		if _, ok := s.cases[string(val.Bytes())]; !ok {
			s.cases[string(val.Bytes())] = r
		}
	}
	return r
}

func (s *ExprSwitch) forward(vec vector.Any) bool {
	defer clear(s.caseIndexes)
	// Cases are matched by their encoded values so super values (e.g.,
	// fused elements of an unnested array) are defused, options are
	// unwrapped to match cases of their payloads, and unions are ripped
	// to match cases of their underlying values.  A none matches only a
	// case of a none, since its encoding is empty like that of a value
	// such as 0 or "".
	exprVec := vector.Apply(vector.ApplyRipUnions, func(vecs ...vector.Any) vector.Any {
		return vecs[0]
	}, expr.UnwrapOptions(s.defuse.Eval(s.expr.Eval(vec))))
	// Options have been unwrapped, so each none is in a vector.None,
	// which is exprVec or one of its values if it's a vector.Dynamic.
	allNone := exprVec.Kind() == vector.KindNone
	d, _ := exprVec.(*vector.Dynamic)
	var nones []bool
	if d != nil {
		nones = make([]bool, len(d.Values))
		for tag, vec := range d.Values {
			nones[tag] = vec != nil && vec.Kind() == vector.KindNone
		}
	}
	for i := range exprVec.Len() {
		var route *route
		if allNone || d != nil && nones[d.Tags[i]] {
			route = s.noneRoute
		} else {
			s.builder.Truncate()
			exprVec.Serialize(&s.builder, i)
			route = s.cases[string(s.builder.Bytes().Body())]
		}
		if route == nil {
			route = s.defaultRoute
		}
		if route != nil {
			s.caseIndexes[route] = append(s.caseIndexes[route], i)
		}
	}
	for route, index := range s.caseIndexes {
		if !route.send(vector.Pick(vec, index), nil) {
			return false
		}
	}
	return true
}

// isNone reports whether val is a none, either an option's or not.
func isNone(val super.Value) bool {
	return super.TypeUnder(val.Type()) == super.TypeNone || val.IsNone()
}
