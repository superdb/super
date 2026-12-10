package optimizer

import (
	"errors"
	"slices"
	"strings"

	"github.com/superdb/super/compiler/dag"
	"github.com/superdb/super/order"
	"github.com/superdb/super/pkg/field"
)

// analyzeSortKeys returns how an input order maps to an output order based
// on the semantics of the operator.  Note that an order can go from unknown
// to known (e.g., sort) or from known to unknown (e.g., conflicting parallel paths).
// Also, when op is an Aggregate operator, its input direction (where the
// order key is presumed to be the primary grouping key) is set based
// on the in sort key.  This is clumsy and needs to change.
// See issue #2658.
func (o *Optimizer) analyzeSortKeys(op dag.Op, in order.SortKeys) (order.SortKeys, error) {
	switch op := op.(type) {
	case *dag.TableScan:
		// Ignore in and just return the sort order of the table.
		table, err := o.lookupTable(op.ID)
		if err != nil {
			return nil, err
		}
		return table.SortKeys, nil
	case *dag.SortOp:
		return sortKeysOfSortExprs(op.Exprs), nil
	case *dag.TopOp:
		return sortKeysOfSortExprs(op.Exprs), nil
	}
	if in.IsNil() {
		return nil, nil
	}
	switch op := op.(type) {
	case *dag.ListerScan:
		// This shouldn't happen.
		return nil, errors.New("internal error: dag.Lister encountered in anaylzeSortKeys")
	case *dag.FilterOp, *dag.HeadOp, *dag.InferOp, *dag.PassOp, *dag.UniqOp, *dag.TailOp, *dag.FuseOp, *dag.OutputOp:
		return in, nil
	case *dag.ValuesOp:
		if len(op.Exprs) != 1 {
			return nil, nil
		}
		rec, ok := op.Exprs[0].(*dag.RecordExpr)
		if !ok {
			return nil, nil
		}
		assignments, ok := recordAssignments(rec, nil, nil)
		if !ok {
			return nil, nil
		}
		// Each key's order survives independently but the order of a
		// secondary key is meaningful only if the keys before it survive.
		// Values keeps only the fields it assigns, so a key survives only
		// as one of them.
		var out order.SortKeys
		for _, key := range in {
			keys := analyzeAssignments(assignments, order.SortKeys{key})
			if keys.IsNil() || !slices.ContainsFunc(assignments, func(a dag.Assignment) bool {
				return fieldOf(a.LHS).Equal(keys[0].Path)
			}) {
				break
			}
			out = append(out, keys...)
		}
		return out, nil
	case *dag.DropOp:
		var paths []field.Path
		for _, f := range op.Args {
			paths = append(paths, fieldOf(f))
		}
		return truncateSortKeys(in, paths), nil
	case *dag.RenameOp:
		out := slices.Clone(in)
		for _, assignment := range op.Args {
			lhs, rhs := fieldOf(assignment.LHS), fieldOf(assignment.RHS)
			if lhs == nil || rhs == nil {
				return nil, nil
			}
			// Keys under the destination are clobbered unless they're
			// also under the source.
			for k, key := range out {
				if overlaps(key.Path, lhs) && !key.Path.HasPrefix(rhs) {
					out = out[:k]
					break
				}
			}
			// Keys under the source move to the destination.
			for k, key := range out {
				if key.Path.HasPrefix(rhs) {
					path := append(slices.Clone(lhs), key.Path[len(rhs):]...)
					out[k] = order.NewSortKey(key.Order, path)
				}
			}
		}
		if len(out) == 0 {
			return nil, nil
		}
		return out, nil
	case *dag.AggregateOp:
		// The output is in the order of the primary grouping key only.
		if isKeyOfAggregate(op, in) {
			return in[:1], nil
		}
		return nil, nil
	case *dag.PutOp:
		var paths []field.Path
		for _, assignment := range op.Args {
			paths = append(paths, fieldOf(assignment.LHS))
		}
		return truncateSortKeys(in, paths), nil
	default:
		return nil, nil
	}
}

// truncateSortKeys returns the keys of in that precede the first key that is
// changed by an assignment to or removal of any of paths since the order of
// a key is meaningful only if the keys before it are unchanged.  A nil path
// is presumed to change any key.
func truncateSortKeys(in order.SortKeys, paths []field.Path) order.SortKeys {
	for k, key := range in {
		for _, path := range paths {
			if path == nil || overlaps(key.Path, path) {
				if k == 0 {
					return nil
				}
				return in[:k]
			}
		}
	}
	return in
}

// overlaps returns true if a change to either path changes the other.
func overlaps(a, b field.Path) bool {
	return a.HasPrefix(b) || b.HasPrefix(a)
}

// sortKeysOfSortExprs returns the sort keys for the longest prefix of exprs
// that are field references.
func sortKeysOfSortExprs(exprs []dag.SortExpr) order.SortKeys {
	var keys order.SortKeys
	for _, e := range exprs {
		key, ok := sortKeyOfExpr(e.Key, e.Order)
		if !ok {
			break
		}
		keys = append(keys, key)
	}
	return keys
}

func sortKeyOfExpr(e dag.Expr, o order.Which) (order.SortKey, bool) {
	key := fieldOf(e)
	if key == nil {
		return order.SortKey{}, false
	}
	return order.NewSortKey(o, key), true
}

// isKeyOfAggregate returns true iff any of a's grouping keys is the
// same as the given primary-key sort order or an order-preserving function
// thereof.
func isKeyOfAggregate(a *dag.AggregateOp, in order.SortKeys) bool {
	if in.IsNil() {
		return false
	}
	key := in[0].Path
	for _, outputKeyExpr := range a.Keys {
		groupingKey := fieldOf(outputKeyExpr.LHS)
		if groupingKey.Equal(key) {
			rhsExpr := outputKeyExpr.RHS
			rhs := fieldOf(rhsExpr)
			if rhs.Equal(key) || orderPreservingCall(rhsExpr, groupingKey) {
				return true
			}
		}
	}
	return false
}

func orderPreservingCall(e dag.Expr, key field.Path) bool {
	if call, ok := e.(*dag.CallExpr); ok {
		switch call.Tag {
		// There are probably other functions we could cover.
		// It would be good if the function declaration included
		// the info we need here.  See issue #2660.
		case "bucket", "ceil", "floor", "round":
			if len(call.Args) >= 1 && fieldOf(call.Args[0]).Equal(key) {
				return true
			}
		}
	}
	return false
}

func analyzeAssignments(assignments []dag.Assignment, sortKeys order.SortKeys) order.SortKeys {
	if sortKeys.IsNil() {
		return nil
	}
	key := sortKeys[0].Path
	// This loop implements a very simple data flow analysis where we
	// track the known order through the scoreboard.  If on exit, there
	// is more than one field of known order, the current optimization
	// framework cannot handle this so we return unknown (order.Nil)
	// as a conservative stance to prevent any problematic optimizations.
	// If there is precisely one field of known order, then that is the
	// sort key we return.  In a future version of the optimizer, we will
	// generalize this scoreboard concept across the flowgraph for a
	// comprehensive approach to dataflow analysis.  See issue #2756.
	scoreboard := make(map[string]field.Path)
	scoreboard[fieldKey(key)] = key
	for _, a := range assignments {
		lhs := fieldOf(a.LHS)
		rhs := fieldOf(a.RHS)
		if lhs == nil {
			// If we cannot statically determine the data flow,
			// we give up and return unknown.  This is overly
			// conservative in general and will miss optimization
			// opportunities, e.g., we could do dependency
			// analysis of a complex RHS expression.
			return nil
		}
		lhsKey := fieldKey(lhs)
		if rhs == nil {
			// If the RHS depends on a well-defined set of fields
			// (none of which are unambiguous like this.foo[this.bar]),
			// and if all of such dependencies do not have an order
			// to preserve, then we can continue along by clearing
			// the LHS from the scoreboard knowing that is being set
			// to something that does not have a defined order.
			dependencies, ok := FieldsOf(a.RHS)
			if !ok {
				return nil
			}
			for _, d := range dependencies {
				key := fieldKey(d)
				if _, ok := scoreboard[key]; ok {
					// There's a dependency on an ordered
					// field but we're not sophisticated
					// enough here to know if this preserves
					// its order...
					return nil
				}
			}
			// There are no RHS dependencies on an ordered input.
			// Clobber the LHS if present from the scoreboard and continue.
			delete(scoreboard, lhsKey)
			continue
		}
		rhsKey := fieldKey(rhs)
		if _, ok := scoreboard[rhsKey]; ok {
			scoreboard[lhsKey] = lhs
			continue
		}
		// LHS is in the scoreboard and the RHS isn't, so
		// we know for sure there is no ordering guarantee
		// on the LHS field.  So clobber it and continue.
		delete(scoreboard, lhsKey)
	}
	if len(scoreboard) != 1 {
		return nil
	}
	for _, f := range scoreboard {
		return order.SortKeys{order.NewSortKey(sortKeys[0].Order, f)}
	}
	panic("unreachable")
}

// recordAssignments converts a record into an equivalent list of assignments.
// It returns false if rec contains a spread.
func recordAssignments(rec *dag.RecordExpr, path field.Path, out []dag.Assignment) ([]dag.Assignment, bool) {
	for _, elem := range rec.Elems {
		f, ok := elem.(*dag.Field)
		if !ok {
			return nil, false
		}
		p := append(slices.Clone(path), f.Name)
		if child, ok := f.Value.(*dag.RecordExpr); ok {
			if out, ok = recordAssignments(child, p, out); !ok {
				return nil, false
			}
			continue
		}
		out = append(out, dag.Assignment{
			Kind: "Assignment",
			LHS:  dag.NewThis(p.Chain()),
			RHS:  f.Value,
		})
	}
	return out, true
}

func fieldKey(f field.Path) string {
	return strings.Join(f, "\x00")
}

func fieldOf(e dag.Expr) field.Path {
	if this, ok := e.(*dag.ThisExpr); ok {
		return this.Chain.Path()
	}
	return nil
}

func FieldsOf(e dag.Expr) (field.List, bool) {
	if e == nil {
		return nil, false
	}
	switch e := e.(type) {
	case *dag.SearchExpr, *dag.PrimitiveExpr:
		return nil, true
	case *dag.ThisExpr:
		return field.List{e.Chain.Path()}, true
	case *dag.UnaryExpr:
		return FieldsOf(e.Operand)
	case *dag.BinaryExpr:
		lhs, ok := FieldsOf(e.LHS)
		if !ok {
			return nil, false
		}
		rhs, ok := FieldsOf(e.RHS)
		if !ok {
			return nil, false
		}
		return append(lhs, rhs...), true
	case *dag.CondExpr:
		// finish with issue #2756
		return nil, false
	case *dag.CallExpr:
		// finish with issue #2756
		return nil, false
	case *dag.RegexpMatchExpr:
		return FieldsOf(e.Expr)
	case *dag.StringMatchExpr:
		return FieldsOf(e.Expr)
	case *dag.RecordExpr:
		// finish with issue #2756
		return nil, false
	case *dag.ArrayExpr:
		// finish with issue #2756
		return nil, false
	case *dag.SetExpr:
		// finish with issue #2756
		return nil, false
	case *dag.MapExpr:
		// finish with issue #2756
		return nil, false
	default:
		return nil, false
	}
}
