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
	if val == nil {
		s.defaultRoute = r
	} else {
		s.cases[string(val.Bytes())] = r
	}
	return r
}

func (s *ExprSwitch) forward(vec vector.Any) bool {
	defer clear(s.caseIndexes)
	// Cases are matched by their encoded values so super values (e.g.,
	// fused elements of an unnested array) are defused and unions are
	// ripped to match cases of their underlying values.
	exprVec := vector.Apply(vector.ApplyRipUnions, func(vecs ...vector.Any) vector.Any {
		return vecs[0]
	}, s.defuse.Eval(s.expr.Eval(vec)))
	for i := range exprVec.Len() {
		s.builder.Truncate()
		exprVec.Serialize(&s.builder, i)
		route, ok := s.cases[string(s.builder.Bytes().Body())]
		if !ok {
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
