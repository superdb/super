package optimizer

import (
	"bytes"
	"reflect"
	"strconv"

	"github.com/superdb/super"
	"github.com/superdb/super/compiler/dag"
	"github.com/superdb/super/compiler/rungen"
	"github.com/superdb/super/runtime/expr/function"
	"github.com/superdb/super/sup"
)

// foldConstants replaces each expression in v that computes a value from
// constants alone, e.g., CAST('1995-03-15' AS date), which is
// bucket(cast("1995-03-15", <timestamp>), 1d), or that date plus an interval,
// with the literal of its value so later passes can treat it as a constant,
// e.g., to push a comparison with it below a join or into a scan.
//
// v is a pointer to the part of the DAG to fold, e.g., a *dag.Seq.  The
// optimizer folds each sequence after the passes that substitute constants
// into expressions, e.g., mergeValuesOps, which turns values {x:1} | values
// x+1 into values 1+1, and before pushdown.
func foldConstants(v any) {
	dag.WalkT(reflect.ValueOf(v), func(e dag.Expr) dag.Expr {
		if literal := foldConstant(e); literal != nil {
			return literal
		}
		return e
	})
}

// foldConstant returns the literal of the value of e if e depends only on
// constants (see isConstantExpr) and its value is a non-null primitive value
// whose literal parses back to it.  Otherwise, e.g., for an error, a value of
// a named or complex type, or -0 and IPv4-mapped IPv6 addresses, whose
// literals don't give them exactly, it returns nil and leaves e to the
// runtime.
func foldConstant(e dag.Expr) *dag.PrimitiveExpr {
	if _, ok := e.(*dag.TypeExpr); ok || dag.IsConst(e) || !isConstantExpr(e) {
		return nil
	}
	sctx := super.NewContext()
	val, err := rungen.EvalAtCompileTime(sctx, &dag.MainExpr{Expr: e})
	if err != nil || val.IsNull() {
		return nil
	}
	if super.TypeID(val.Type()) >= super.IDType {
		return nil
	}
	// A PrimitiveExpr holds a literal, not a value, and rungen parses the
	// literal to get the value, so folding is safe only if the literal
	// parses back to val exactly.  Some don't since sup.FormatValue doesn't
	// round-trip every value, e.g., it formats -0 as 0. and an IPv4-mapped
	// IPv6 address as ::ffff:1.2.3.4, which the SUP parser rejects.
	literal := sup.FormatValue(val)
	if v, err := sup.ParseValue(sctx, literal); err != nil || v.Type() != val.Type() || !bytes.Equal(v.Bytes(), val.Bytes()) {
		return nil
	}
	return &dag.PrimitiveExpr{Kind: "PrimitiveExpr", Value: literal}
}

// isConstantExpr returns true if the value of e depends only on the constants
// in it, i.e., e doesn't read its input (this), and doesn't call a volatile
// function (see function.IsVolatile), which is never folded, or a
// user-defined function, which may recurse, or contain an aggregate or a
// subquery.  Each expression that reads its input, e.g., a field access or a
// search, does so with a this in it.  A map() call has a this in its lambda,
// which is each element of its array, so it isn't folded either.  A type in e
// must be primitive since EvalAtCompileTime doesn't have the named and complex
// types of the query.
func isConstantExpr(e dag.Expr) bool {
	ok := true
	dag.WalkT(reflect.ValueOf(&e), func(e dag.Expr) dag.Expr {
		switch e := e.(type) {
		case *dag.ThisExpr, *dag.AggExpr, *dag.BadExpr, *dag.SubqueryExpr:
			ok = false
		case *dag.CallExpr:
			ok = ok && !isUserFunc(e.Tag) && !function.IsVolatile(e.Tag)
		case *dag.TypeExpr:
			ok = ok && e.ID < super.IDTypeComplex
		}
		return e
	})
	return ok
}

// isUserFunc returns true if tag is the tag of a call to a user-defined
// function, which is its number (an index into dag.Main.Funcs).
func isUserFunc(tag string) bool {
	_, err := strconv.Atoi(tag)
	return err == nil
}
