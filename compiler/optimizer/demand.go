package optimizer

import (
	"slices"

	"github.com/superdb/super/compiler/dag"
	"github.com/superdb/super/compiler/optimizer/demand"
	"github.com/superdb/super/pkg/field"
)

type demandTable map[dag.Op]demand.Demand

// analyzeDemand computes the demandTable for seq given that all of its
// output is needed.  It does not modify seq.
func analyzeDemand(seq dag.Seq) demandTable {
	a := &demandAnalyzer{table: make(demandTable)}
	a.demandForSeq(seq, demand.All())
	return a.table
}

func DemandForSeq(seq dag.Seq, downstreams ...demand.Demand) []demand.Demand {
	a := &demandAnalyzer{table: make(demandTable)}
	return a.demandForSeq(seq, downstreams...)
}

type demandAnalyzer struct {
	table demandTable
	// materializing is true if the values flowing into the op being analyzed
	// reach an operator that materializes them (e.g., sort), in which case
	// the demand for them can't be type-only.  A materializing operator sees
	// all of the fields of its input values, including those demanded only
	// for their types by other operators upstream of it or on other paths.
	materializing bool
}

func (a *demandAnalyzer) demandForSeq(seq dag.Seq, downstreams ...demand.Demand) []demand.Demand {
	for _, op := range slices.Backward(seq) {
		downstreams = a.demandForOp(op, downstreams)
	}
	return downstreams
}

func (a *demandAnalyzer) demandForOp(op dag.Op, downstreams []demand.Demand) []demand.Demand {
	out := a.demandForOpInput(op, downstreams)
	switch op.(type) {
	case *dag.AggregateOp, *dag.UnnestOp, *dag.ValuesOp:
		// The input values don't flow through these operators.
		a.materializing = false
	case *dag.HashJoinOp, *dag.InferOp, *dag.MergeOp, *dag.SortOp, *dag.TopOp:
		a.materializing = true
	}
	if a.materializing {
		for i := range out {
			out[i] = demand.WithoutTypes(out[i])
		}
	}
	return out
}

// demandForPath returns the demand for the input of path, which is one of
// several paths whose input values are shared (e.g., by a fork), and sets
// *materializing if they reach a materializing operator on the path.
func (a *demandAnalyzer) demandForPath(path dag.Seq, downstream demand.Demand, materializing *bool) demand.Demand {
	save := a.materializing
	d := demand.Union(a.demandForSeq(path, downstream)...)
	*materializing = *materializing || a.materializing
	a.materializing = save
	return d
}

func (a *demandAnalyzer) demandForOpInput(op dag.Op, downstreams []demand.Demand) []demand.Demand {
	a.table[op] = demand.Union(downstreams...)
	switch op := op.(type) {
	case *dag.ForkOp:
		// A fork has one input, which every path reads, so its demand is
		// the union of the paths' demands.
		d := demand.None()
		var materializing bool
		for i, p := range op.Paths {
			i := min(i, len(downstreams)-1)
			d = demand.Union(d, a.demandForPath(p, downstreams[i], &materializing))
		}
		a.materializing = materializing
		return []demand.Demand{d}
	case *dag.HashJoinOp:
		downstream := downstreams[0]
		left := demand.GetKey(downstream, op.LeftAlias)
		left = demand.Union(left, a.demandForExpr(op.LeftKey))
		right := demand.GetKey(downstream, op.RightAlias)
		right = demand.Union(right, a.demandForExpr(op.RightKey))
		return []demand.Demand{left, right}
	case *dag.JoinOp:
		d := demand.Union(downstreams[0], a.demandForExpr(op.Cond))
		left := demand.GetKey(d, op.LeftAlias)
		right := demand.GetKey(d, op.RightAlias)
		return []demand.Demand{left, right}
	case *dag.ScatterOp:
		d := demand.None()
		var materializing bool
		for i, p := range op.Paths {
			i := min(i, len(downstreams)-1)
			d = demand.Union(d, a.demandForPath(p, downstreams[i], &materializing))
		}
		a.materializing = materializing
		return []demand.Demand{d}
	case *dag.SwitchOp:
		d := a.demandForExpr(op.Expr)
		var materializing bool
		for i, c := range op.Cases {
			d = demand.Union(d, a.demandForExpr(c.Expr))
			i := min(i, len(downstreams)-1)
			d = demand.Union(d, a.demandForPath(c.Path, downstreams[i], &materializing))
		}
		a.materializing = materializing
		return []demand.Demand{d}
	default:
		return []demand.Demand{a.demandForSimpleOp(op, demand.Union(downstreams...))}
	}
}

func (a *demandAnalyzer) demandForSimpleOp(op dag.Op, downstream demand.Demand) demand.Demand {
	switch op := op.(type) {
	case *dag.AggregateOp:
		d := demand.None()
		for _, assignment := range op.Keys {
			d = demand.Union(d, a.demandForExpr(assignment.RHS))
		}
		for _, assignment := range op.Aggs {
			d = demand.Union(d, a.demandForExpr(assignment.RHS))
		}
		return d
	case *dag.CombineOp:
		return downstream
	case *dag.CountOp:
		return demand.Union(downstream, a.demandForExpr(op.Expr))
	case *dag.DebugOp:
		d := demand.Union(downstream, a.demandForExpr(op.Expr))
		return demand.Union(d, a.demandForExpr(op.Filter))
	case *dag.DistinctOp:
		return demand.Union(downstream, a.demandForExpr(op.Expr))
	case *dag.DropOp:
		return withoutAssertsOn(downstream, op.Args)
	case *dag.FilterOp:
		return demand.Union(downstream, a.demandForExpr(op.Expr))
	case *dag.FuseOp:
		return demand.All()
	case *dag.HeadOp:
		return downstream
	case *dag.InferOp:
		return downstream
	case *dag.LoadOp:
		return demand.All()
	case *dag.MergeOp:
		return a.demandForSortExprs(op.Exprs, downstream)
	case *dag.OutputOp:
		return demand.All()
	case *dag.PassOp:
		return downstream
	case *dag.PutOp:
		return a.demandForAssignments(op.Args, withoutAssertsOn(downstream, assignmentLvals(op.Args, false)))
	case *dag.RenameOp:
		return a.demandForAssignments(op.Args, withoutAssertsOn(downstream, assignmentLvals(op.Args, true)))
	case *dag.SkipOp:
		return downstream
	case *dag.SortOp:
		return a.demandForSortExprs(op.Exprs, downstream)
	case *dag.TailOp:
		return downstream
	case *dag.TopOp:
		return a.demandForSortExprs(op.Exprs, downstream)
	case *dag.UniqOp:
		// Uniq compares entire values.
		return demand.All()
	case *dag.UnnestOp:
		return a.demandForExpr(op.Expr)
	case *dag.ValuesOp:
		d := demand.None()
		for _, e := range op.Exprs {
			d = demand.Union(d, a.demandForExpr(e))
		}
		return d

	case *dag.CommitMetaScan, *dag.DeleterScan, *dag.DeleteScan, *dag.DBMetaScan:
		return demand.None()
	case *dag.FileScan:
		// Traverse the pushdown filters so any subqueries within them
		// are entered into the table.
		if mf := op.Pushdown.MetaFilter; mf != nil {
			a.demandForExpr(mf.Expr)
		}
		if df := op.Pushdown.DataFilter; df != nil {
			a.demandForExpr(df.Expr)
		}
		return demand.None()
	case *dag.HTTPScan, *dag.ListerScan, *dag.MaterializedScan, *dag.NullScan, *dag.TableMetaScan, *dag.TableScan:
		return demand.None()
	case *dag.RobotScan:
		return demand.Union(a.demandForExpr(op.Expr), a.demandForExpr(op.Method), a.demandForExpr(op.Headers), a.demandForExpr(op.Body))
	case *dag.SeqScan:
		if mf := op.Pushdown.MetaFilter; mf != nil {
			a.demandForExpr(mf.Expr)
		}
		if df := op.Pushdown.DataFilter; df != nil {
			a.demandForExpr(df.Expr)
		}
		a.demandForExpr(op.KeyPruner)
		return demand.None()
	case *dag.SlicerOp:
		return demand.None()
	}
	panic(op)
}

func (a *demandAnalyzer) demandForExpr(expr dag.Expr) demand.Demand {
	switch expr := expr.(type) {
	case nil:
		return demand.None()
	case *dag.AggExpr:
		if expr.Name == "fuse" || expr.Name == "superfuse" {
			// These depend only on the types of their argument.
			if d, ok := typeDemand(expr.Expr, false); ok {
				return demand.Union(d, a.demandForExpr(expr.Filter))
			}
		}
		return demand.Union(a.demandForExpr(expr.Expr), a.demandForExpr(expr.Filter))
	case *dag.ArrayExpr:
		return a.demandForArrayOrSetExpr(expr.Elems)
	case *dag.BinaryExpr:
		return demand.Union(a.demandForExpr(expr.LHS), a.demandForExpr(expr.RHS))
	case *dag.CallExpr:
		if isTypeFunc(expr) {
			if d, ok := typeDemand(expr.Args[0], true); ok {
				return d
			}
		}
		if expr.Tag == "is" && len(expr.Args) == 2 {
			// is depends only on the type of its first argument,
			// including the types inside its unions and options, which a
			// type assertion looks inside.
			if d, ok := typeDemand(expr.Args[0], false); ok {
				return demand.Union(d, a.demandForExpr(expr.Args[1]))
			}
		}
		d := demand.None()
		for _, arg := range expr.Args {
			d = demand.Union(d, a.demandForExpr(arg))
		}
		return d
	case *dag.CondExpr:
		return demand.Union(a.demandForExpr(expr.Cond),
			demand.Union(a.demandForExpr(expr.Then), a.demandForExpr(expr.Else)))
	case *dag.DotExpr:
		if hasTypeAssert(expr.LHS) {
			if d, ok := pathDemand(expr, demand.All()); ok {
				return d
			}
		}
		return a.demandForExpr(expr.LHS)
	case *dag.IndexExpr:
		return demand.Union(a.demandForExpr(expr.Expr), a.demandForExpr(expr.Index))
	case *dag.IsNullExpr:
		return a.demandForExpr(expr.Expr)
	case *dag.TypeAssertExpr:
		if d, ok := pathDemand(expr, demand.All()); ok {
			return d
		}
		return demand.Union(a.demandForExpr(expr.Expr), a.demandForExpr(expr.Type))
	case *dag.MatchExpr:
		// The results are evaluated on their inputs, not on this, so only
		// the inputs (and the matched value and case types) demand fields
		// of this.
		d := demand.Union(a.demandForExpr(expr.Expr), a.demandForExpr(expr.ElseInput))
		for _, c := range expr.Cases {
			d = demand.Union(d, a.demandForExpr(c.Type), a.demandForExpr(c.Input))
		}
		return d
	case *dag.PrimitiveExpr, *dag.TypeExpr:
		return demand.None()
	case *dag.MapCallExpr:
		return a.demandForExpr(expr.Expr)
	case *dag.MapExpr:
		d := demand.None()
		for _, e := range expr.Entries {
			d = demand.Union(d, a.demandForExpr(e.Key))
			d = demand.Union(d, a.demandForExpr(e.Value))
		}
		return d
	case *dag.RecordExpr:
		d := demand.None()
		for _, e := range expr.Elems {
			switch e := e.(type) {
			case *dag.Field:
				d = demand.Union(d, a.demandForExpr(e.Value))
			case *dag.Spread:
				d = demand.Union(d, a.demandForExpr(e.Expr))
			default:
				panic(e)
			}
		}
		return d
	case *dag.RegexpMatchExpr:
		return a.demandForExpr(expr.Expr)
	case *dag.StringMatchExpr:
		return a.demandForExpr(expr.Expr)
	case *dag.RegexpSearchExpr:
		return a.demandForExpr(expr.Expr)
	case *dag.SearchExpr:
		return a.demandForExpr(expr.Expr)
	case *dag.SetExpr:
		return a.demandForArrayOrSetExpr(expr.Elems)
	case *dag.SliceExpr:
		return demand.Union(a.demandForExpr(expr.Expr),
			demand.Union(a.demandForExpr(expr.From), a.demandForExpr(expr.To)))
	case *dag.SubqueryExpr:
		// The body's input values don't flow past it.
		save := a.materializing
		a.materializing = false
		d := demand.Union(a.demandForSeq(expr.Body, demand.All())...)
		a.materializing = save
		return d
	case *dag.ThisExpr:
		d := demand.All()
		for _, elem := range slices.Backward(expr.Chain) {
			d = demand.Key(elem.ID, d)
		}
		return d
	case *dag.UnaryExpr:
		return a.demandForExpr(expr.Operand)
	}
	panic(expr)
}

// typeDemand returns the demand for the type of expr and true if the type
// depends only on the types of paths of this (and on the tags of their
// unions and options, which a type-only projection loads), e.g., a path,
// under applied to a path, or a field of either.  If shallow is true, only
// the type of the value of expr itself is needed, so for a path, the tags of
// its unions and options aren't (see demand.ShallowTypesOnly), but under
// and a field of under need them.
func typeDemand(expr dag.Expr, shallow bool) (demand.Demand, bool) {
	switch expr := expr.(type) {
	case *dag.ThisExpr:
		d := demand.TypesOnly()
		if shallow {
			d = demand.ShallowTypesOnly()
		}
		for _, elem := range slices.Backward(expr.Chain) {
			d = demand.Key(elem.ID, d)
		}
		return d, true
	case *dag.CallExpr:
		if expr.Tag == "under" && len(expr.Args) == 1 {
			return typeDemand(expr.Args[0], false)
		}
	case *dag.DotExpr:
		// The type of a field of a value depends only on the type of the
		// value, e.g., typeof(under(this).a), since a type-only projection
		// of a record has all of its fields.
		return typeDemand(expr.LHS, false)
	}
	return nil, false
}

// withoutAssertsOn returns d for the output of an operator that changes the
// values at lvals (e.g., put) with the demands for assertions replaced (see
// demand.WithoutAssertsOn) for the values whose types the operator changes,
// since a value may have an asserted type in the output but not in the input.
func withoutAssertsOn(d demand.Demand, lvals []dag.Expr) demand.Demand {
	var paths []field.Path
	for _, lval := range lvals {
		this, ok := lval.(*dag.ThisExpr)
		if !ok {
			// A dynamic path may change any value.
			return demand.WithoutAsserts(d)
		}
		paths = append(paths, this.Chain.Path())
	}
	return demand.WithoutAssertsOn(d, paths)
}

// assignmentLvals returns the paths changed by assignments, which are the
// LHSs and, if rhs is true (for a rename), the RHSs too.
func assignmentLvals(assignments []dag.Assignment, rhs bool) []dag.Expr {
	var lvals []dag.Expr
	for _, a := range assignments {
		lvals = append(lvals, a.LHS)
		if rhs {
			lvals = append(lvals, a.RHS)
		}
	}
	return lvals
}

// pathDemand returns the demand for expr, where inner is the demand for the
// value of expr, and true if expr is a path of this through fields and type
// assertions of type expressions, e.g., this.(T).a or this.a.(T).
func pathDemand(expr dag.Expr, inner demand.Demand) (demand.Demand, bool) {
	switch expr := expr.(type) {
	case *dag.ThisExpr:
		d := inner
		for _, elem := range slices.Backward(expr.Chain) {
			d = demand.Key(elem.ID, d)
		}
		return d, true
	case *dag.DotExpr:
		return pathDemand(expr.LHS, demand.Key(expr.RHS, inner))
	case *dag.TypeAssertExpr:
		if typ, ok := expr.Type.(*dag.TypeExpr); ok {
			return pathDemand(expr.Expr, demand.Assert(typ.ID, inner))
		}
	}
	return nil, false
}

func hasTypeAssert(expr dag.Expr) bool {
	switch expr := expr.(type) {
	case *dag.DotExpr:
		return hasTypeAssert(expr.LHS)
	case *dag.TypeAssertExpr:
		return true
	}
	return false
}

// isTypeFunc returns true if call is a call to a built-in function whose
// result depends only on the type of its argument.
func isTypeFunc(call *dag.CallExpr) bool {
	if len(call.Args) != 1 {
		return false
	}
	switch call.Tag {
	case "kind", "typeof", "supertypeof":
		return true
	}
	return false
}

func (a *demandAnalyzer) demandForArrayOrSetExpr(elems []dag.VectorElem) demand.Demand {
	d := demand.None()
	for _, e := range elems {
		switch e := e.(type) {
		case *dag.Spread:
			d = demand.Union(d, a.demandForExpr(e.Expr))
		case *dag.VectorValue:
			d = demand.Union(d, a.demandForExpr(e.Expr))
		default:
			panic(e)
		}
	}
	return d
}

func (a *demandAnalyzer) demandForAssignments(assignments []dag.Assignment, downstream demand.Demand) demand.Demand {
	d := downstream
	for _, assign := range assignments {
		if _, ok := assign.LHS.(*dag.ThisExpr); ok {
			// Assignment clobbers a static field.
			d = demand.Delete(d, a.demandForExpr(assign.LHS))
		} else {
			// Add anything needed by a dynamic field.
			d = demand.Union(d, a.demandForExpr(assign.LHS))
		}
		d = demand.Union(d, a.demandForExpr(assign.RHS))
	}
	return d
}

func (a *demandAnalyzer) demandForSortExprs(sortExprs []dag.SortExpr, downstream demand.Demand) demand.Demand {
	if len(sortExprs) == 0 {
		// Need all fields to guess sort key.
		return demand.All()
	}
	d := downstream
	for _, s := range sortExprs {
		d = demand.Union(d, a.demandForExpr(s.Key))
	}
	return d
}
