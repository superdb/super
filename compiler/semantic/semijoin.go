package semantic

import (
	"slices"
	"uuid"

	"github.com/superdb/super"
	"github.com/superdb/super/compiler/semantic/sem"
	"github.com/superdb/super/pkg/field"
)

// semiJoin rewrites the conjuncts of the filter predicate e that test the
// row a ref refers to, as in "where p(deref(r))", into a semi-join that tests
// whether the ref is among the keys of the rows of its table for which the
// test is true, as in
//
//	where r in [from table | where p(this) | values key]
//
// The subquery is uncorrelated, so it's materialized once, and "in" searches
// its result with a hash set (see expr.PredicateWalk), so instead of looking
// up the row of each ref, the table is searched once (with its filter pushed
// into the scan) and each ref is tested by hashing its key.  When a key is in
// more than one row, the result is undefined (and may differ from deref's),
// as tables are meant to have unique keys.
//
// A conjunct is a candidate if every deref (or resolve) in it has the same
// argument r, r's type is a ref type (so its refs are to one table), and the
// rest of it doesn't depend on the input (so it's a function of deref(r)
// alone).  The candidates with the same r are rewritten together as one
// semi-join if their conjunction isn't true for a none (the value of deref
// for a ref whose key isn't in the table) or an error (the value of resolve
// for such a ref and of either for an error), which the rewrite would drop
// since neither is in the subquery's result.
//
// The table is read at the head of its main branch, as deref reads it.
func (t *translator) semiJoin(e sem.Expr) sem.Expr {
	if len(t.derefTypes) == 0 {
		return e
	}
	conjuncts := splitAnd(e)
	type group struct {
		ref     sem.Expr
		typ     *super.TypeRef
		members []int
	}
	var groups []*group
	for k, c := range conjuncts {
		ref, typ, ok := t.derefOf(c)
		if !ok {
			continue
		}
		i := slices.IndexFunc(groups, func(g *group) bool { return eqExpr(g.ref, ref) })
		if i < 0 {
			i = len(groups)
			groups = append(groups, &group{ref: ref, typ: typ})
		}
		groups[i].members = append(groups[i].members, k)
	}
	var changed bool
	for _, g := range groups {
		pred := conjuncts[g.members[0]]
		for _, k := range g.members[1:] {
			pred = sem.NewBinaryExpr(pred, "and", pred, conjuncts[k])
		}
		in, ok := t.semiJoinPred(pred, g.ref, g.typ)
		if !ok {
			continue
		}
		conjuncts[g.members[0]] = in
		for _, k := range g.members[1:] {
			conjuncts[k] = nil
		}
		changed = true
	}
	if !changed {
		return e
	}
	var out sem.Expr
	for _, c := range conjuncts {
		if c == nil {
			continue
		}
		if out == nil {
			out = c
		} else {
			out = sem.NewBinaryExpr(e, "and", out, c)
		}
	}
	return out
}

func splitAnd(e sem.Expr) []sem.Expr {
	if b, ok := e.(*sem.BinaryExpr); ok && b.Op == "and" {
		return append(splitAnd(b.LHS), splitAnd(b.RHS)...)
	}
	return []sem.Expr{e}
}

// derefOf returns the argument of the derefs in e and its ref type (with any
// named types removed) if e is a candidate for semiJoin.
func (t *translator) derefOf(e sem.Expr) (sem.Expr, *super.TypeRef, bool) {
	var refExpr sem.Expr
	var refType super.Type
	ok := true
	walkExprs(e, func(e sem.Expr) bool {
		switch e := e.(type) {
		case *sem.SubqueryExpr, *sem.MapCallExpr, *sem.FuncRef, *sem.AggFunc, *sem.AggRef:
			// These may refer to the input in ways the walk doesn't see.
			ok = false
		case *sem.CallExpr:
			if !isDerefCall(e) {
				return true
			}
			typ, found := t.derefTypes[e]
			if !found || len(e.Args) != 1 {
				ok = false
			} else if refExpr == nil {
				refExpr, refType = e.Args[0], typ
				ok = simpleRef(refExpr)
			} else if !eqExpr(refExpr, e.Args[0]) {
				ok = false
			}
			return false
		}
		return ok
	})
	if !ok || refExpr == nil {
		return nil, nil, false
	}
	for {
		named, isNamed := refType.(*super.TypeNamed)
		if !isNamed {
			break
		}
		refType = named.Type
	}
	ref, isRef := refType.(*super.TypeRef)
	if !isRef {
		return nil, nil, false
	}
	// The rest of e must not depend on the input.
	ev := newEvaluator(t, t.resolver.funcs)
	if !ev.expr(replaceDeref(e, sem.NewLiteral(e, super.None, t.defs))) || len(ev.errs) > 0 || ev.bad {
		return nil, nil, false
	}
	return refExpr, ref, true
}

// simpleRef returns true if the argument of a deref may be copied out of it
// (it may depend on the input but nothing may be hidden in it).
func simpleRef(e sem.Expr) bool {
	ok := true
	walkExprs(e, func(e sem.Expr) bool {
		switch e := e.(type) {
		case *sem.SubqueryExpr, *sem.MapCallExpr, *sem.FuncRef, *sem.AggFunc, *sem.AggRef:
			ok = false
		case *sem.CallExpr:
			if isDerefCall(e) {
				ok = false
			}
		}
		return ok
	})
	return ok
}

// semiJoinPred returns the semi-join for pred, a function of deref(ref) for a
// ref of type typ, or false if pred is true for a none or an error or the
// table's key isn't known.
func (t *translator) semiJoinPred(pred, ref sem.Expr, typ *super.TypeRef) (sem.Expr, bool) {
	for _, arg := range []sem.Expr{
		sem.NewLiteral(pred, super.None, t.defs),
		sem.NewCall(pred, "error", []sem.Expr{sem.NewLiteral(pred, super.NewString("deref"), t.defs)}),
	} {
		if !t.falseForConst(replaceDeref(pred, arg)) {
			return nil, false
		}
	}
	keyPath, found := t.env.TableKey(t.ctx, typ.Table)
	if !found {
		return nil, false
	}
	commit, err := t.env.CommitObject(t.ctx, typ.Table, "main")
	if err != nil {
		return nil, false
	}
	rowType := t.tableType(pred, typ.Table, commit)
	key := sem.NewThis(pred, field.NewChain(keyPath...))
	filter := replaceDeref(pred, sem.NewThis(pred, nil))
	if !hasKeyType(rowType, keyPath, typ.Type) {
		// A ref refers only to a row whose key has the ref's key type
		// (while "in" would match, e.g., 1 and 1::int32).
		typeOf := sem.NewCall(pred, "typeof", []sem.Expr{sem.CopyExpr(key)})
		keyType := sem.NewLiteral(pred, t.sctx.LookupTypeValue(typ.Type), t.defs)
		filter = sem.NewBinaryExpr(pred, "and", sem.NewBinaryExpr(pred, "==", typeOf, keyType), filter)
	}
	body := sem.Seq{
		&sem.TableScan{
			Node:   pred,
			ID:     typ.Table,
			Commit: commit,
			Type:   rowType,
		},
		&sem.FilterOp{Node: pred, Expr: filter},
		&sem.ValuesOp{Node: pred, Exprs: []sem.Expr{key}},
	}
	subquery, _ := t.newSubqueryExpr(pred, true, false, body, typ.Type)
	in := sem.NewBinaryExpr(pred, "in", sem.CopyExpr(ref), subquery)
	t.semiJoins = append(t.semiJoins, semiJoinRec{in, pred, typ.Table})
	return in, true
}

// falseForConst returns true if e is a constant expression that doesn't
// evaluate to true.
func (t *translator) falseForConst(e sem.Expr) bool {
	ev := newEvaluator(t, t.resolver.funcs)
	if !ev.expr(e) || len(ev.errs) > 0 || ev.bad {
		return false
	}
	val, ok := ev.maybeEval(t.sctx, e)
	if !ok {
		return false
	}
	return !(super.TypeUnder(val.Type()) == super.TypeBool && val.AsBool())
}

// isDerefCall returns true for a call to deref or resolve, which for a ref
// both evaluate to its row (and for a ref whose key isn't in the table to a
// none or an error).
func isDerefCall(call *sem.CallExpr) bool {
	return call.Tag == "deref" || call.Tag == "resolve"
}

// replaceDeref returns a copy of e with each deref or resolve call replaced by a copy of
// with.
func replaceDeref(e sem.Expr, with sem.Expr) sem.Expr {
	return exprWalk(sem.CopyExpr(e), func(e sem.Expr) (sem.Expr, bool) {
		if call, ok := e.(*sem.CallExpr); ok && isDerefCall(call) {
			return sem.CopyExpr(with), true
		}
		return e, false
	})
}

// walkExprs calls visit for e and, if visit returns true, for each of its
// subexpressions.  It doesn't change e.
func walkExprs(e sem.Expr, visit func(sem.Expr) bool) {
	exprWalk(e, func(e sem.Expr) (sem.Expr, bool) {
		return e, !visit(e)
	})
}

// hasKeyType returns true if every row of type rowType has a key at path of
// type keyType.
func hasKeyType(rowType super.Type, path field.Path, keyType super.Type) bool {
	typ := rowType
	for _, name := range path {
		rec, ok := super.TypeUnder(typ).(*super.TypeRecord)
		if !ok {
			return false
		}
		if typ, ok = rec.TypeOfField(name); !ok {
			return false
		}
	}
	return typ == keyType
}

type semiJoinRec struct {
	in    *sem.BinaryExpr
	pred  sem.Expr
	table uuid.UUID
}

// undoSemiJoins undoes each semi-join of semiJoin for a table that the query
// puts rows into, since deref sees the rows a query puts but the semi-join's
// subquery doesn't.  Its "in" becomes "true and p(deref(r))", and its
// subquery, no longer referred to, isn't run.
func (t *translator) undoSemiJoins() {
	for _, s := range t.semiJoins {
		if t.putTables[s.table] {
			s.in.Op = "and"
			s.in.LHS = sem.NewLiteral(s.in, super.True, t.defs)
			s.in.RHS = s.pred
		}
	}
}
