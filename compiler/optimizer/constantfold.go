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
// e.g., to push a comparison with it below a join or into a scan.  Expressions
// are folded bottom up, so one whose operands fold is folded too.
//
// Only operators and calls to built-in functions that aren't volatile (see
// function.IsVolatile) are folded.  Calls to user-defined functions (which may
// recurse or call a volatile function) and volatile built-ins (e.g., now() and
// put()) aren't evaluated, nor are subqueries, though the constants within
// their arguments and bodies are folded.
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

// foldConstant returns the literal of the value of e if e is an operator or a
// call to a built-in function that isn't volatile whose operands are constants
// and primitive types and its value is a non-null primitive value whose
// literal parses back to it.  Otherwise, e.g., for an error, a value of a
// named or complex type, or -0 and IPv4-mapped IPv6 addresses, whose literals
// don't give them exactly, it returns nil and leaves e to the runtime.
func foldConstant(e dag.Expr) *dag.PrimitiveExpr {
	switch e := e.(type) {
	case *dag.BinaryExpr:
		if !isConstantOperand(e.LHS) || !isConstantOperand(e.RHS) {
			return nil
		}
	case *dag.UnaryExpr:
		if !isConstantOperand(e.Operand) {
			return nil
		}
	case *dag.CallExpr:
		if isUserFunc(e.Tag) || function.IsVolatile(e.Tag) {
			return nil
		}
		for _, arg := range e.Args {
			if !isConstantOperand(arg) {
				return nil
			}
		}
	default:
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

// isConstantOperand returns true if e is a constant (see dag.IsConst), e.g., a
// literal or an array of literals, or a primitive type.
func isConstantOperand(e dag.Expr) bool {
	if e, ok := e.(*dag.TypeExpr); ok {
		return e.ID < super.IDTypeComplex
	}
	return dag.IsConst(e)
}

// isUserFunc returns true if tag is the tag of a call to a user-defined
// function, which is its number (an index into dag.Main.Funcs).
func isUserFunc(tag string) bool {
	_, err := strconv.Atoi(tag)
	return err == nil
}
