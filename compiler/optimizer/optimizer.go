package optimizer

import (
	"context"
	"errors"
	"fmt"
	"reflect"
	"slices"
	"uuid"

	"github.com/superdb/super/compiler/dag"
	"github.com/superdb/super/compiler/optimizer/demand"
	"github.com/superdb/super/db"
	"github.com/superdb/super/order"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/runtime/exec"
	"github.com/superdb/super/sup"
)

type Optimizer struct {
	ctx  context.Context
	env  *exec.Environment
	db   *db.Root
	nent int
}

func New(ctx context.Context, env *exec.Environment) *Optimizer {
	var root *db.Root
	if env != nil {
		root = env.DB()
	}
	return &Optimizer{
		ctx: ctx,
		env: env,
		db:  root,
	}
}

// mergeFilters transforms the DAG by merging adjacent filter operators so that,
// e.g., "where a | where b" becomes "where a and b".
//
// Note: mergeFilters does not descend into dag.OverExpr.Scope, so it cannot
// merge filters in "over" expressions like "sum(over a | where b | where c)".
func mergeFilters(seq dag.Seq) dag.Seq {
	walkT(reflect.ValueOf(&seq), func(seq dag.Seq) dag.Seq {
		// Start at the next to last element and work toward the first.
		for i := len(seq) - 2; i >= 0; i-- {
			if f1, ok := seq[i].(*dag.FilterOp); ok {
				if f2, ok := seq[i+1].(*dag.FilterOp); ok {
					// Merge the second filter into the
					// first and then delete the second.
					f1.Expr = dag.NewBinaryExpr("and", f1.Expr, f2.Expr)
					seq.Delete(i+1, i+2)
				}
			}
		}
		return seq
	})
	return seq
}

func removePassOps(seq dag.Seq) dag.Seq {
	return Walk(seq, func(seq dag.Seq) dag.Seq {
		for i := 0; i < len(seq); i++ {
			if _, ok := seq[i].(*dag.PassOp); ok {
				seq.Delete(i, i+1)
				i--
				continue
			}
		}
		if len(seq) == 0 {
			seq = dag.Seq{dag.Pass}
		}
		return seq
	})
}

func Walk(seq dag.Seq, post func(dag.Seq) dag.Seq) dag.Seq {
	for _, op := range seq {
		switch op := op.(type) {
		case *dag.ForkOp:
			for k := range op.Paths {
				op.Paths[k] = Walk(op.Paths[k], post)
			}
		case *dag.ScatterOp:
			for k := range op.Paths {
				op.Paths[k] = Walk(op.Paths[k], post)
			}
		}
	}
	return post(seq)
}

func walkEntries(seq dag.Seq, post func(dag.Seq) (dag.Seq, error)) (dag.Seq, error) {
	for _, op := range seq {
		switch op := op.(type) {
		case *dag.ForkOp:
			for k := range op.Paths {
				seq, err := walkEntries(op.Paths[k], post)
				if err != nil {
					return nil, err
				}
				op.Paths[k] = seq
			}
		case *dag.ScatterOp:
			for k := range op.Paths {
				seq, err := walkEntries(op.Paths[k], post)
				if err != nil {
					return nil, err
				}
				op.Paths[k] = seq
			}
		}
	}
	return post(seq)
}

// Optimize transforms the DAG by attempting to lift stateless operators
// from the downstream sequence into the trunk of each data source in the From
// operator at the entry point of the DAG.  Once these paths are lifted,
// it also attempts to move any candidate filtering operations into the
// source's pushdown predicate.  This should be called before ParallelizeScan().
// TBD: we need to do pushdown for search/cut to optimize columnar extraction.
func (o *Optimizer) Optimize(main *dag.Main) error {
	rewriteStringMatches(main)
	for _, m := range main.MaterializedDefs {
		seq, err := o.optimizeSeq(m.Body)
		if err != nil {
			return err
		}
		m.Body = seq
	}
	seq, err := o.optimizeSeq(main.Body)
	if err != nil {
		return err
	}
	main.Body = seq
	return nil
}

func (o *Optimizer) optimizeSeq(seq dag.Seq) (dag.Seq, error) {
	seq = liftFilterOps(seq)
	seq = mergeFilters(seq)
	seq = mergeValuesOps(seq)
	inlineRecordExprSpreads(seq)
	seq = convertOuterJoins(seq)
	seq = liftFiltersIntoJoins(seq)
	replaceJoinWithHashJoin(seq)
	seq = joinFilterPullup(seq)
	seq = removePassOps(seq)
	seq = replaceSortAndHeadOrTailWithTop(seq)
	o.optimizeParallels(seq)
	seq = mergeFilters(seq)
	seq, err := o.optimizeSourcePaths(seq)
	if err != nil {
		return nil, err
	}
	seq = removePassOps(seq)
	table := analyzeDemand(seq)
	for removeDeadFields(table) {
		table = analyzeDemand(seq)
	}
	if err := o.addSortKeyDemand(seq, table); err != nil {
		return nil, err
	}
	setProjections(table)
	setPushdownUnordered(seq, false)
	return seq, nil
}

// addSortKeyDemand adds the table's sort keys to the demand for each
// SeqScan preceded by a SlicerOp since the scan merges the overlapping
// objects of each slice by the sort keys.
func (o *Optimizer) addSortKeyDemand(seq dag.Seq, table demandTable) error {
	return dag.WalkTWithError(reflect.ValueOf(&seq), func(seq dag.Seq) (dag.Seq, error) {
		for k := 1; k < len(seq); k++ {
			scan, ok := seq[k].(*dag.SeqScan)
			if !ok {
				continue
			}
			if _, ok := seq[k-1].(*dag.SlicerOp); !ok {
				continue
			}
			sortKeys, err := o.sortKeysOfSource(scan)
			if err != nil {
				return nil, err
			}
			d, ok := table[scan]
			if !ok {
				continue
			}
			for _, key := range sortKeys {
				d = demand.Union(d, demandForExpr(dag.NewThis(key.Path.Chain())))
			}
			table[scan] = d
		}
		return seq, nil
	})
}

func (o *Optimizer) OptimizeDeleter(main *dag.Main, replicas int) error {
	seq := main.Body
	if len(seq) != 3 {
		return errors.New("internal error: bad deleter structure")
	}
	scan, ok := seq[0].(*dag.DeleteScan)
	if !ok {
		return errors.New("internal error: bad deleter structure")
	}
	filter, ok := seq[1].(*dag.FilterOp)
	if !ok {
		return errors.New("internal error: bad deleter structure")
	}
	output, ok := seq[2].(*dag.OutputOp)
	if !ok {
		return errors.New("internal error: bad deleter structure")
	}
	lister := &dag.ListerScan{
		Kind:   "ListerScan",
		Table:  scan.ID,
		Commit: scan.Commit,
	}
	sortKeys, err := o.sortKeysOfSource(lister)
	if err != nil {
		return err
	}
	deleter := &dag.DeleterScan{
		Kind:  "DeleterScan",
		Table: scan.ID,
		Where: filter.Expr,
		//XXX KeyPruner?
	}
	lister.KeyPruner = maybeNewRangePruner(filter.Expr, sortKeys)
	scatter := &dag.ScatterOp{Kind: "ScatterOp"}
	for range replicas {
		scatter.Paths = append(scatter.Paths, dag.CopySeq(dag.Seq{deleter}))
	}
	var merge dag.Op
	sortKey, ok := sortKeys.Primary()
	if !ok {
		merge = &dag.CombineOp{Kind: "CombineOp"}
	} else {
		merge = &dag.MergeOp{
			Kind: "MergeOp",
			Exprs: []dag.SortExpr{{
				Key:   dag.NewThis(sortKey.Path.Chain()),
				Order: sortKey.Order,
				Nulls: sortKey.Order.NullsMax(true),
			}},
		}
	}
	main.Body = dag.Seq{lister, scatter, merge, output}
	return nil
}

func (o *Optimizer) optimizeSourcePaths(seq dag.Seq) (dag.Seq, error) {
	err := dag.WalkTWithError(reflect.ValueOf(&seq), func(seq dag.Seq) (dag.Seq, error) {
		if len(seq) == 0 {
			return nil, errors.New("internal error: optimizer encountered empty sequential operator")
		}
		chain := seq[1:]
		if len(chain) == 0 {
			// Nothing to push down.
			return seq, nil
		}
		o.propagateSortKey(seq, []order.SortKeys{nil})
		// See if we can lift a filtering predicate into the source op.
		// Filter might be nil in which case we just put the chain back
		// on the source op and zero out the source's filter.
		filter, chain := matchFilter(chain)
		switch op := seq[0].(type) {
		case *dag.TableScan:
			o.nent++
			// Here we transform a TableScan into a Lister followed by one or more chains
			// of slicers and sequence scanners.
			lister := &dag.ListerScan{
				Kind:   "ListerScan",
				Table:  op.ID,
				Commit: op.Commit,
			}
			// Check to see if we can add a range pruner when the sort key is used
			// in a normal filtering operation.
			sortKeys, err := o.sortKeysOfSource(op)
			if err != nil {
				return nil, err
			}
			lister.KeyPruner = maybeNewRangePruner(filter, sortKeys)
			seq = dag.Seq{lister}
			_, _, orderRequired, err := o.concurrentPath(chain, sortKeys)
			if err != nil {
				return nil, err
			}
			if orderRequired {
				seq = append(seq, &dag.SlicerOp{Kind: "SlicerOp"})
			}
			scan := &dag.SeqScan{
				Kind:      "SeqScan",
				Table:     op.ID,
				Commit:    op.Commit,
				KeyPruner: lister.KeyPruner,
			}
			if filter != nil {
				// Table objects are BSUP so the reader applies the
				// filter.  The demand pass comes subsequently and will
				// add the projections.
				scan.Pushdown.DataFilter = &dag.ScanFilter{Expr: filter}
				scan.Pushdown.MetaFilter = newMetaFilter(filter)
			}
			seq = append(seq, scan)
			seq = append(seq, chain...)
		case *dag.FileScan:
			o.nent++
			if filter != nil {
				// Here, we install the filter without a projection.
				// The demand pass comes subsequently and will add
				// the projection.
				op.Pushdown.DataFilter = &dag.ScanFilter{Expr: filter}
				op.Pushdown.MetaFilter = newMetaFilter(filter)
				if !slices.ContainsFunc(op.Formats, func(s string) bool { return s != "bsup" }) {
					// We only have BSUP and the BSUP reader applies
					// the filter so drop the dag.FilterOp.
					seq = append(dag.Seq{op}, chain...)
				}
			}
		case *dag.CommitMetaScan:
			o.nent++
			if op.Tap {
				sortKeys, err := o.sortKeysOfSource(op)
				if err != nil {
					return nil, err
				}
				// Check to see if we can add a range pruner when the sort key is used
				// in a normal filtering operation.
				op.KeyPruner = maybeNewRangePruner(filter, sortKeys)
				// Delete the downstream operators when we are tapping the object list.
				o, ok := seq[len(seq)-1].(*dag.OutputOp)
				if !ok {
					o = &dag.OutputOp{Kind: "OutputOp", Name: "main"}
				}
				seq = dag.Seq{op, o}
			}
		}
		return seq, nil
	})
	return seq, err
}

func (o *Optimizer) SortKeys(seq dag.Seq) ([]order.SortKeys, error) {
	return o.propagateSortKey(dag.CopySeq(seq), []order.SortKeys{nil})
}

// propagateSortKey analyzes a Seq and attempts to push the scan order of the data source
// into the first downstream aggregation.  (We could continue the analysis past that
// point but don't bother yet because we do not yet support any optimization
// past the first aggregation.)  For parallel paths, we propagate
// the scan order if its the same at egress of all of the paths.
func (o *Optimizer) propagateSortKey(seq dag.Seq, parents []order.SortKeys) ([]order.SortKeys, error) {
	if len(seq) == 0 {
		return parents, nil
	}
	for _, op := range seq {
		var err error
		parents, err = o.propagateSortKeyOp(op, parents)
		if err != nil {
			return []order.SortKeys{nil}, err
		}
	}
	return parents, nil
}

func (o *Optimizer) propagateSortKeyOp(op dag.Op, parents []order.SortKeys) ([]order.SortKeys, error) {
	switch op.(type) {
	case *dag.HashJoinOp, *dag.JoinOp:
		return []order.SortKeys{nil}, nil
	}
	// If the op is not a join then condense sort order into a single parent,
	// since all the ops only care about the sort order of multiple parents if
	// the SortKey of all parents is unified.
	var parent order.SortKeys
	for k, p := range parents {
		if k == 0 {
			parent = p
		} else if !parent.Equal(p) {
			parent = nil
			break
		}
	}
	switch op := op.(type) {
	case *dag.AggregateOp:
		return []order.SortKeys{nil}, nil
	case *dag.ForkOp:
		var keys []order.SortKeys
		for _, seq := range op.Paths {
			out, err := o.propagateSortKey(seq, []order.SortKeys{parent})
			if err != nil {
				return nil, err
			}
			keys = append(keys, out...)
		}
		return keys, nil
	case *dag.ScatterOp:
		var keys []order.SortKeys
		for _, seq := range op.Paths {
			out, err := o.propagateSortKey(seq, []order.SortKeys{parent})
			if err != nil {
				return nil, err
			}
			keys = append(keys, out...)
		}
		return keys, nil
	case *dag.MergeOp:
		sortKeys := sortKeysOfSortExprs(op.Exprs)
		if len(sortKeys) != len(op.Exprs) || !sortKeys.Equal(parent) {
			sortKeys = nil
		}
		return []order.SortKeys{sortKeys}, nil
	case *dag.TableScan, *dag.ListerScan, *dag.SeqScan:
		out, err := o.sortKeysOfSource(op)
		return []order.SortKeys{out}, err
	default:
		out, err := o.analyzeSortKeys(op, parent)
		return []order.SortKeys{out}, err
	}
}

func (o *Optimizer) sortKeysOfSource(op dag.Op) (order.SortKeys, error) {
	switch op := op.(type) {
	case *dag.FileScan:
		return nil, nil
	case *dag.HTTPScan:
		return nil, nil
	case *dag.TableScan:
		return o.sortKey(op.ID)
	case *dag.ListerScan:
		return o.sortKey(op.Table)
	case *dag.SeqScan:
		return o.sortKey(op.Table)
	case *dag.CommitMetaScan:
		if op.Tap && op.Meta == "objects" {
			// For a tap into the object stream, we compile the downstream
			// DAG as if it were a normal query (so the optimizer can prune
			// objects etc.) but we execute it in the end as a meta-query.
			return o.sortKey(op.Table)
		}
		return nil, nil //XXX is this right?
	default:
		return nil, fmt.Errorf("internal error: unknown source type %T", op)
	}
}

func (o *Optimizer) sortKey(id uuid.UUID) (order.SortKeys, error) {
	table, err := o.lookupTable(id)
	if err != nil {
		return nil, err
	}
	return table.SortKeys, nil
}

func (o *Optimizer) lookupTable(id uuid.UUID) (*db.Table, error) {
	if o.db == nil {
		return nil, errors.New("internal error: database operation requires database operating context")
	}
	// This is fast because of the table cache in the database.
	return o.db.OpenTable(o.ctx, id)
}

// matchFilter attempts to find a filter from the front seq
// and returns the filter's expression (and the modified seq) so
// we can lift the filter predicate into the scanner.
func matchFilter(seq dag.Seq) (dag.Expr, dag.Seq) {
	if len(seq) == 0 {
		return nil, seq
	}
	filter, ok := seq[0].(*dag.FilterOp)
	if !ok {
		return nil, seq
	}
	return filter.Expr, seq[1:]
}

// inlineRecordExprSpreads transforms "{...{a}}" to "{a}" and then removes
// the duplicate fields this may create while preserving the runtime's
// semantics for a record expression, where a field of the same name as an
// earlier field replaces it in place and a field whose value is none deletes
// it (so that a subsequent field of that name is appended).  For example,
// "{d:3,...{d:1},...{d:2}}" becomes "{d:2}".
func inlineRecordExprSpreads(v any) {
	walkT(reflect.ValueOf(v), func(r *dag.RecordExpr) *dag.RecordExpr {
		var elems []dag.RecordElem
		for _, elem := range r.Elems {
			if s, ok := elem.(*dag.Spread); ok {
				if r2, ok := s.Expr.(*dag.RecordExpr); ok {
					elems = append(elems, r2.Elems...)
					continue
				}
			}
			elems = append(elems, elem)
		}
		r.Elems = dedupeRecordElems(elems)
		return r
	})
}

// dedupeRecordElems removes duplicate fields from elems as described in
// inlineRecordExprSpreads.  A duplicate is left in place for the runtime to
// handle when a spread whose fields aren't known appears between the two
// fields (since the spread might update the field) or when the earlier
// field's value might be none at runtime (since the later field would then
// be appended rather than replacing the earlier field in place).
func dedupeRecordElems(elems []dag.RecordElem) []dag.RecordElem {
	var out []dag.RecordElem
	index := map[string]int{}
	for _, elem := range elems {
		f, ok := elem.(*dag.Field)
		if !ok {
			// The spread may update any field so stop deduping across it.
			clear(index)
			out = append(out, elem)
			continue
		}
		k, ok := index[f.Name]
		if !ok {
			index[f.Name] = len(out)
			out = append(out, f)
			continue
		}
		prev := out[k].(*dag.Field)
		switch {
		case isNoneLiteral(f.Value):
			out = slices.Delete(out, k, k+1)
			delete(index, f.Name)
			for name, j := range index {
				if j > k {
					index[name] = j - 1
				}
			}
		case isNonNoneLiteral(prev.Value):
			out[k] = f
		default:
			index[f.Name] = len(out)
			out = append(out, f)
		}
	}
	return out
}

func isNoneLiteral(e dag.Expr) bool {
	p, ok := e.(*dag.PrimitiveExpr)
	return ok && p.Value == "none"
}

// isNonNoneLiteral reports whether e is a constant that isn't none, which
// is all that matters for deduping since none is the only value that
// deletes a field.
func isNonNoneLiteral(e dag.Expr) bool {
	switch e := e.(type) {
	case *dag.PrimitiveExpr:
		return e.Value != "none"
	case *dag.RecordExpr, *dag.ArrayExpr, *dag.SetExpr, *dag.MapExpr:
		// A container expression is never none even if its elements are.
		return true
	}
	return false
}

func joinFilterPullup(seq dag.Seq) dag.Seq {
	seq = mergeFilters(seq)
	for i := 0; i <= len(seq)-3; i++ {
		fork, isfork := seq[i].(*dag.ForkOp)
		style, leftAlias, rightAlias, isjoin := isJoin(seq[i+1])
		filter, isfilter := seq[i+2].(*dag.FilterOp)
		if !isfork || !isjoin || !isfilter {
			continue
		}
		if len(fork.Paths) != 2 {
			panic(seq[i])
		}
		pushLeft, pushRight := pushableSides(style)
		var remaining []dag.Expr
		for _, e := range splitPredicate(filter.Expr) {
			if pullup, ok := pullupExpr(leftAlias, e); ok && pushLeft {
				fork.Paths[0] = append(fork.Paths[0], dag.NewFilterOp(pullup))
				continue
			}
			if pullup, ok := pullupExpr(rightAlias, e); ok && pushRight {
				fork.Paths[1] = append(fork.Paths[1], dag.NewFilterOp(pullup))
				continue
			}
			remaining = append(remaining, e)
		}
		if len(remaining) == 0 {
			// Filter has been fully pulled up and can be removed.
			seq.Delete(i+2, i+3)
		} else {
			seq[i+2] = dag.NewFilterOp(buildConjunction(remaining))
		}
		fork.Paths[0] = joinFilterPullup(fork.Paths[0])
		fork.Paths[1] = joinFilterPullup(fork.Paths[1])
	}
	return seq
}

func isJoin(op dag.Op) (string, string, string, bool) {
	switch op := op.(type) {
	case *dag.HashJoinOp:
		return op.Style, op.LeftAlias, op.RightAlias, true
	case *dag.JoinOp:
		return op.Style, op.LeftAlias, op.RightAlias, true
	default:
		return "", "", "", false
	}
}

// pushableSides reports whether a filter on the left or right side of a join
// of the given style may be applied to that side's input before the join.
// It may not for the side that an outer join preserves when unmatched, i.e.,
// the right side of a left join, the left side of a right join, and the right
// side of an anti join, since filtering that input would turn values that
// the filter removes into unmatched values instead.
func pushableSides(style string) (left, right bool) {
	switch style {
	case "inner", "cross", "":
		return true, true
	case "left", "anti":
		return true, false
	case "right":
		return false, true
	}
	return false, false
}

func buildConjunction(exprs []dag.Expr) dag.Expr {
	out := exprs[0]
	for _, e := range exprs[1:] {
		out = dag.NewBinaryExpr("and", e, out)
	}
	return out
}

func splitPredicate(e dag.Expr) []dag.Expr {
	if b, ok := e.(*dag.BinaryExpr); ok && b.Op == "and" {
		return append(splitPredicate(b.LHS), splitPredicate(b.RHS)...)
	}
	return []dag.Expr{e}
}

func pullupExpr(alias string, expr dag.Expr) (dag.Expr, bool) {
	e, ok := expr.(*dag.BinaryExpr)
	if !ok {
		return nil, false
	}
	if e.Op == "and" {
		lhs, lok := pullupExpr(alias, e.LHS)
		rhs, rok := pullupExpr(alias, e.RHS)
		if !lok || !rok {
			return nil, false
		}
		return dag.NewBinaryExpr("and", lhs, rhs), true
	}
	if e.Op == "or" {
		lhs, lok := pullupExpr(alias, e.LHS)
		rhs, rok := pullupExpr(alias, e.RHS)
		if !lok || !rok {
			return nil, false
		}
		return dag.NewBinaryExpr("or", lhs, rhs), true

	}
	var c dag.Expr
	var this *dag.ThisExpr
	constFirst := false
	if t, ok := e.LHS.(*dag.ThisExpr); ok && dag.IsConst(e.RHS) {
		this, c = t, e.RHS
	} else if t, ok := e.RHS.(*dag.ThisExpr); ok && dag.IsConst(e.LHS) {
		this, c, constFirst = t, e.LHS, true
	}
	if c == nil || this == nil || len(this.Chain) < 1 || this.Chain[0].ID != alias {
		return nil, false
	}
	path := dag.NewThis(slices.Clone(this.Chain[1:]))
	if constFirst {
		return dag.NewBinaryExpr(e.Op, c, path), true
	}
	return dag.NewBinaryExpr(e.Op, path, c), true
}

func liftFilterOps(seq dag.Seq) dag.Seq {
	walkT(reflect.ValueOf(&seq), func(seq dag.Seq) dag.Seq {
		for i := len(seq) - 2; i >= 0; i-- {
			y, ok := seq[i].(*dag.ValuesOp)
			if !ok || len(y.Exprs) != 1 {
				continue
			}
			re, ok1 := y.Exprs[0].(*dag.RecordExpr)
			f, ok2 := seq[i+1].(*dag.FilterOp)
			// Lifting a filter past a values operator that calls
			// put would skip or repeat the put.
			if !ok1 || !ok2 || hasThisWithEmptyPath(f) || hasSubqueryWithThis(f) || hasPut(re) {
				continue
			}
			fields, spread, ok := recordElemsFieldsAndSpread(re.Elems)
			if !ok {
				continue
			}
			f = dag.CopyOp(f).(*dag.FilterOp)
			liftOK := true
			walkT(reflect.ValueOf(f), func(e dag.Expr) dag.Expr {
				if !liftOK {
					return e
				}
				this, ok := e.(*dag.ThisExpr)
				if !ok {
					return e
				}
				key := this.Chain[0].ID
				e1, ok := fields[key]
				if !ok {
					if spread == nil {
						return noSuchField(key)
					}
					// Copy spread so f and y don't share dag.Exprs.
					e, liftOK = addChainToExpr(dag.CopyExpr(spread), this.Chain)
					return e
				}
				// Copy e1 so f and y don't share dag.Exprs.
				e, liftOK = addChainToExpr(dag.CopyExpr(e1), this.Chain[1:])
				return e
			})
			if liftOK {
				seq[i], seq[i+1] = f, y
			}
		}
		return seq
	})
	return seq
}

func mergeValuesOps(seq dag.Seq) dag.Seq {
	return Walk(seq, func(seq dag.Seq) dag.Seq {
		for i := 0; i+1 < len(seq); i++ {
			v1, ok := seq[i].(*dag.ValuesOp)
			if !ok || len(v1.Exprs) != 1 || hasThisWithEmptyPath(seq[i+1]) || hasSubqueryWithThis(seq[i+1]) {
				continue
			}
			re1, ok := v1.Exprs[0].(*dag.RecordExpr)
			// Merging a values operator that calls put would drop
			// the put if its field isn't used or repeat it if it's
			// used more than once.
			if !ok || hasPut(re1) {
				continue
			}
			v1TopLevelFields, v1TopLevelSpread, ok := recordElemsFieldsAndSpread(re1.Elems)
			if !ok {
				continue
			}
			mergeOK := true
			propagateV1Fields := func(e dag.Expr) dag.Expr {
				if !mergeOK {
					return e
				}
				this, ok := e.(*dag.ThisExpr)
				if !ok {
					return e
				}
				id := this.Chain.Path()[0]
				v1Expr, ok := v1TopLevelFields[id]
				if !ok {
					if v1TopLevelSpread == nil {
						return noSuchField(id)
					}
					e, mergeOK = addChainToExpr(v1TopLevelSpread, this.Chain)
					return e
				}
				e, mergeOK = addChainToExpr(v1Expr, this.Chain[1:])
				return e
			}
			var mergedOp dag.Op
			switch op := seq[i+1].(type) {
			case *dag.AggregateOp:
				op = dag.CopyOp(op).(*dag.AggregateOp)
				for i := range op.Keys {
					walkT(reflect.ValueOf(&op.Keys[i].RHS), propagateV1Fields)
				}
				for i := range op.Aggs {
					walkT(reflect.ValueOf(&op.Aggs[i].RHS), propagateV1Fields)
				}
				mergedOp = op
			case *dag.ValuesOp:
				op = dag.CopyOp(op).(*dag.ValuesOp)
				walkT(reflect.ValueOf(op.Exprs), propagateV1Fields)
				mergedOp = op
			default:
				continue
			}
			if mergeOK {
				inlineRecordExprSpreads(mergedOp)
				seq[i] = mergedOp
				seq.Delete(i+1, i+2)
				i--
			}
		}
		return seq
	})
}

// hasSubqueryWithThis reports whether v contains a subquery that references
// this after the first operator of its body.  Those operators see their own
// values as this, not the subquery's input, so the rewrites of this that
// merge or lift an operator past a values operator would change them.
func hasSubqueryWithThis(v any) bool {
	var found bool
	walkT(reflect.ValueOf(v), func(s *dag.SubqueryExpr) *dag.SubqueryExpr {
		if len(s.Body) > 1 && hasThis(s.Body[1:]) {
			found = true
		}
		return s
	})
	return found
}

func hasThis(v any) bool {
	var found bool
	walkT(reflect.ValueOf(v), func(this *dag.ThisExpr) *dag.ThisExpr {
		found = true
		return this
	})
	return found
}

func hasThisWithEmptyPath(v any) bool {
	var found bool
	walkT(reflect.ValueOf(v), func(this *dag.ThisExpr) *dag.ThisExpr {
		if len(this.Chain) < 1 {
			found = true
		}
		return this
	})
	return found
}

// addChainToExpr is roughly equivalent to this:
//
//	func simpleAddChainToExpr((e dag.Expr, path []string) dag.Expr {
//	   for _, elem := range path {
//	       e = &dag.Dot{Kind: "Dot", LHS: e, RHS: elem}
//	   }
//	   return e
//	}
//
// addChainToExpr differs in a few ways:
//   - It returns a dag.This when possible.
//   - It descends to a dag.RecordExpr.Elem when possible.
//   - It returns false when it cannot descend to a dag.RecordExpr.Elem.
func addChainToExpr(e dag.Expr, chain field.Chain) (dag.Expr, bool) {
	if len(chain) == 0 {
		return e, true
	}
	switch e := e.(type) {
	case *dag.RecordExpr:
		var spread *dag.Spread
		for _, elem := range slices.Backward(e.Elems) {
			switch elem := elem.(type) {
			case *dag.Field:
				if elem.Name != chain[0].ID {
					continue
				}
				if spread != nil {
					// Don't know which will win.
					return e, false
				}
				return addChainToExpr(elem.Value, chain[1:])
			case *dag.Spread:
				if spread != nil {
					// Don't know which will win.
					return e, false
				}
				spread = elem
			}
		}
		if spread == nil {
			return e, false
		}
		return addChainToExpr(spread.Expr, chain)
	case *dag.ThisExpr:
		return dag.NewThis(slices.Concat(e.Chain, chain)), true
	}
	for _, elem := range chain {
		e = &dag.DotExpr{Kind: "DotExpr", LHS: e, RHS: elem.ID, Noneish: elem.Noneish, Nullish: elem.Nullish}
	}
	return e, true
}

func recordElemsFieldsAndSpread(elems []dag.RecordElem) (map[string]dag.Expr, dag.Expr, bool) {
	fields := map[string]dag.Expr{}
	var spread dag.Expr
	for i, e := range elems {
		switch e := e.(type) {
		case *dag.Field:
			fields[e.Name] = e.Value
		case *dag.Spread:
			if i > 0 {
				return nil, nil, false
			}
			spread = e.Expr
		default:
			panic(e)
		}
	}
	return fields, spread, true
}

// maxTopLimit is the largest limit of a top that replaces a sort.
const maxTopLimit = 1048576

func replaceSortAndHeadOrTailWithTop(seq dag.Seq) dag.Seq {
	walkT(reflect.ValueOf(&seq), func(seq dag.Seq) dag.Seq {
		for i := 0; i+1 < len(seq); i++ {
			sort, ok := seq[i].(*dag.SortOp)
			if !ok {
				continue
			}
			if skip, ok := seq[i+1].(*dag.SkipOp); ok && i+2 < len(seq) {
				// Turn "sort | skip m | head n" into the equivalent
				// "sort | head m+n | skip m" so the sort and head
				// become a top below.  Leave head 0 alone since it
				// reads no input, and compare n with maxTopLimit-m
				// since m+n might overflow.
				if head, ok := seq[i+2].(*dag.HeadOp); ok && head.Count > 0 && head.Count <= maxTopLimit-skip.Count {
					seq[i+1] = &dag.HeadOp{Kind: "HeadOp", Count: skip.Count + head.Count}
					seq[i+2] = skip
				}
			}
			var limit int
			exprs := sort.Exprs
			reverse := sort.Reverse
			switch op := seq[i+1].(type) {
			case *dag.HeadOp:
				limit = op.Count
			case *dag.TailOp:
				limit = op.Count
				for i, e := range exprs {
					exprs[i].Order = e.Order.Reverse()
				}
				reverse = !reverse
			default:
				continue
			}
			if limit > maxTopLimit {
				// Limit memory consumption since top doesn't
				// spill to disk.
				continue
			}
			seq[i] = &dag.TopOp{
				Kind:    "TopOp",
				Limit:   limit,
				Exprs:   exprs,
				Reverse: reverse && len(exprs) == 0,
			}
			seq.Delete(i+1, i+2)
		}
		return seq
	})
	return seq
}

func walkT[T any](v reflect.Value, post func(T) T) {
	switch v.Kind() {
	case reflect.Array, reflect.Slice:
		for i := range v.Len() {
			walkT(v.Index(i), post)
		}
	case reflect.Interface, reflect.Pointer:
		walkT(v.Elem(), post)
	case reflect.Struct:
		for _, field := range v.Fields() {
			walkT(field, post)
		}
	}
	if v.CanSet() {
		if t, ok := v.Interface().(T); ok {
			v.Set(reflect.ValueOf(post(t)))
		}
	}
}

// setPushdownUnordered walks seq, setting dag.Pushdown.Unordered to reflect
// whether the containing scan can be unordered (i.e., need not preserve the
// order of values in the underlying data source).  setPushdownUnordered returns
// whether seq's input can be unordered.
func setPushdownUnordered(seq dag.Seq, unordered bool) bool {
	for _, op := range slices.Backward(seq) {
		switch op := op.(type) {
		case *dag.AggregateOp:
			unordered = !isOrderedAggregate(op)
		case *dag.CombineOp, *dag.DistinctOp, *dag.HashJoinOp, *dag.JoinOp, *dag.SortOp, *dag.TopOp,
			*dag.HTTPScan, *dag.TableScan,
			*dag.CommitMetaScan, *dag.DBMetaScan, *dag.TableMetaScan:
			unordered = true
		case *dag.FileScan:
			op.Pushdown.Unordered = unordered
			unordered = true
		case *dag.ForkOp:
			for _, p := range op.Paths {
				setPushdownUnordered(p, true)
			}
			unordered = true
		case *dag.MergeOp:
			unordered = false
		case *dag.ScatterOp:
			for _, p := range op.Paths {
				setPushdownUnordered(p, true)
			}
			unordered = true
		case *dag.SwitchOp:
			for _, c := range op.Cases {
				setPushdownUnordered(c.Path, true)
			}
			unordered = true
		}
	}
	return unordered
}

func isOrderedAggregate(agg *dag.AggregateOp) bool {
	return slices.ContainsFunc(agg.Aggs, func(agg dag.Assignment) bool {
		name := agg.RHS.(*dag.AggExpr).Name
		return name == "collect" || name == "array_agg"
	})
}

func noSuchField(key string) dag.Expr {
	msg := fmt.Sprintf("no such field %s", sup.QuotedName(key))
	return dag.NewCall("error", []dag.Expr{&dag.PrimitiveExpr{Kind: "PrimitiveExpr", Value: sup.QuotedString(msg)}})
}
