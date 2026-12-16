package expr

import (
	"github.com/superdb/super"
	samexpr "github.com/superdb/super/runtime/sam/expr"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/vector"
)

type samExpr struct {
	sctx    *super.Context
	samEval samexpr.Evaluator
	sb      scode.Builder
}

func NewSamExpr(sctx *super.Context, sameval samexpr.Evaluator) Evaluator {
	return &samExpr{sctx: sctx, samEval: sameval}
}

func (s *samExpr) Eval(this vector.Any) vector.Any {
	vb := vector.NewDynamicValueBuilder()
	for i := range this.Len() {
		val := vector.ValueAt(&s.sb, this, i)
		vb.Write(s.samEval.Eval(val))
	}
	return vb.Build(s.sctx)
}

type samEvaluator struct {
	sctx    *super.Context
	eval    Evaluator
	builder scode.Builder
}

// NewSamEvaluator returns a samexpr.Evaluator that evaluates eval a value at a
// time.  It is the inverse of NewSamExpr.
func NewSamEvaluator(sctx *super.Context, eval Evaluator) samexpr.Evaluator {
	return &samEvaluator{sctx: sctx, eval: eval}
}

func (s *samEvaluator) Eval(val super.Value) super.Value {
	b := vector.NewValueBuilder(val.Type())
	b.Write(val.Bytes())
	vec := s.eval.Eval(b.Build(s.sctx))
	return vector.ValueAt(&s.builder, vec, 0).Copy()
}
