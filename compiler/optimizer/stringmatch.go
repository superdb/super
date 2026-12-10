package optimizer

import (
	"reflect"
	"regexp/syntax"
	"slices"
	"unicode/utf8"

	"github.com/superdb/super/compiler/dag"
	"github.com/superdb/super/sup"
)

// rewriteStringMatches replaces each RegexpMatchExpr in main whose pattern is
// a literal that the string must equal, start with, end with, or contain with
// an equality comparison or a StringMatchExpr, which are cheaper than running
// a regexp and which the pruner understands.  SQL LIKE patterns such as 'abc',
// 'abc%', and '%abc%' all qualify.  (A match, like a comparison, is a type
// mismatch for a value that isn't a string, so == is equivalent.)
func rewriteStringMatches(main *dag.Main) {
	dag.WalkT(reflect.ValueOf(main), func(e dag.Expr) dag.Expr {
		match, ok := e.(*dag.RegexpMatchExpr)
		if !ok {
			return e
		}
		op, literal, ok := stringMatchOf(match.Pattern)
		if !ok {
			return e
		}
		if op == "==" {
			return dag.NewBinaryExpr("==", match.Expr, &dag.PrimitiveExpr{
				Kind:  "PrimitiveExpr",
				Value: sup.QuotedString(literal),
			})
		}
		return &dag.StringMatchExpr{
			Kind:    "StringMatchExpr",
			Op:      op,
			Literal: literal,
			Expr:    match.Expr,
		}
	})
}

// stringMatchOf returns the operation ("==", "prefix", "suffix", or
// "contains") and literal equivalent to matching the regular expression
// pattern, if there is one.  Patterns of the forms lit, ^lit, lit$, and ^lit$
// qualify, as do those with .* before or after lit.  lit can't ignore case or
// contain U+FFFD, which the regexp engine matches against invalid UTF-8.
func stringMatchOf(pattern string) (string, string, bool) {
	re, err := syntax.Parse(pattern, syntax.Perl)
	if err != nil {
		return "", "", false
	}
	re = re.Simplify()
	var subs []*syntax.Regexp
	switch re.Op {
	case syntax.OpLiteral:
		subs = []*syntax.Regexp{re}
	case syntax.OpConcat:
		subs = re.Sub
	default:
		return "", "", false
	}
	// An unanchored .* matches the empty string, so it doesn't matter.  An
	// anchored one cancels the anchor if . matches every character.
	var begin, end bool
	if len(subs) > 0 && subs[0].Op == syntax.OpBeginText {
		begin = true
		subs = subs[1:]
		if len(subs) > 0 && isAnyStar(subs[0], true) {
			begin = false
			subs = subs[1:]
		}
	} else if len(subs) > 0 && isAnyStar(subs[0], false) {
		subs = subs[1:]
	}
	if n := len(subs); n > 0 && subs[n-1].Op == syntax.OpEndText {
		end = true
		subs = subs[:n-1]
		if n := len(subs); n > 0 && isAnyStar(subs[n-1], true) {
			end = false
			subs = subs[:n-1]
		}
	} else if n := len(subs); n > 0 && isAnyStar(subs[n-1], false) {
		subs = subs[:n-1]
	}
	if len(subs) != 1 {
		return "", "", false
	}
	lit := subs[0]
	if lit.Op != syntax.OpLiteral || lit.Flags&syntax.FoldCase != 0 || slices.Contains(lit.Rune, utf8.RuneError) {
		return "", "", false
	}
	var op string
	switch {
	case begin && end:
		op = "=="
	case begin:
		op = "prefix"
	case end:
		op = "suffix"
	default:
		op = "contains"
	}
	return op, string(lit.Rune), true
}

// isAnyStar reports whether re is .*, where . must match newline if nl is true.
func isAnyStar(re *syntax.Regexp, nl bool) bool {
	if re.Op != syntax.OpStar {
		return false
	}
	op := re.Sub[0].Op
	return op == syntax.OpAnyChar || !nl && op == syntax.OpAnyCharNotNL
}
