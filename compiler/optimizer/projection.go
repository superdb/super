package optimizer

import (
	"github.com/superdb/super/compiler/dag"
	"github.com/superdb/super/compiler/optimizer/demand"
	"github.com/superdb/super/pkg/field"
)

// setProjections pushes the demand in table down into the scans so they
// read only the fields that are needed.
func setProjections(table demandTable) {
	for op, downstream := range table {
		switch op := op.(type) {
		case *dag.FileScan:
			setPushdownProjections(&op.Pushdown, downstream)
		case *dag.SeqScan:
			setPushdownProjections(&op.Pushdown, downstream)
		}
	}
}

// setPushdownProjections sets the projections of p and its filters given
// the demand downstream of the scan.
func setPushdownProjections(p *dag.Pushdown, downstream demand.Demand) {
	if mf := p.MetaFilter; mf != nil {
		mf.HasProjection = true
		mf.Projection = demand.Fields(demand.WithoutTypes(demandForExpr(mf.Expr)))
	}
	if df := p.DataFilter; df != nil {
		// The filters don't use projections with assertions.
		exprDemand := demand.WithoutAsserts(demandForExpr(df.Expr))
		if demand.IsAll(exprDemand) {
			// If the predicate wants to look at the entire this, then it is a candidate
			// for search.  We don't check for sure if it is and let the compiler do
			// that later, but this dataflow analysis here lets us put the candidate
			// in place.
			p.SearchFilter = &dag.ScanFilter{Expr: df.Expr}
		} else {
			df.HasProjection = true
			df.Projection = demand.Fields(exprDemand)
			df.TypeProjection = demand.TypeFields(exprDemand)
			df.ShallowTypeProjection = demand.ShallowTypeFields(exprDemand)
		}
	}
	p.HasProjection = !demand.IsAll(downstream)
	p.Projection = demand.Fields(downstream)
	p.TypeProjection = demand.TypeFields(downstream)
	p.ShallowTypeProjection = demand.ShallowTypeFields(downstream)
	p.AssertProjection = field.FlattenAsserts(demand.AssertProjection(downstream))
}

// demandForExpr returns the demand of expr on its input.
func demandForExpr(expr dag.Expr) demand.Demand {
	a := &demandAnalyzer{table: make(demandTable)}
	return a.demandForExpr(expr)
}
