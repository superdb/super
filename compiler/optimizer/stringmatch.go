package optimizer

import (
	"reflect"

	"github.com/superdb/super/compiler/dag"
	"github.com/superdb/super/pkg/regexplit"
)

// rewriteStringMatches replaces each RegexpMatchExpr in main whose pattern is
// a literal that the string must equal, start with, end with, or contain with
// a StringMatchExpr, which is cheaper than running a regexp and which the
// pruner understands.  SQL LIKE patterns such as 'abc', 'abc%', and '%abc%'
// all qualify.
func rewriteStringMatches(main *dag.Main) {
	dag.WalkT(reflect.ValueOf(main), func(e dag.Expr) dag.Expr {
		match, ok := e.(*dag.RegexpMatchExpr)
		if !ok {
			return e
		}
		op, literal, ok := regexplit.StringMatch(match.Pattern)
		if !ok {
			return e
		}
		return &dag.StringMatchExpr{
			Kind:    "StringMatchExpr",
			Op:      op,
			Literal: literal,
			Expr:    match.Expr,
		}
	})
}
