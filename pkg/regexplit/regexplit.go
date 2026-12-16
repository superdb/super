// Package regexplit finds the literal strings in a regular expression that can
// be tested for, or used to bound its matches, without running it.
//
// A literal is usable only if a string that matches it contains exactly its
// UTF-8 bytes.  So it can't ignore case or contain U+FFFD, which the regexp
// engine matches against any invalid UTF-8 byte.
package regexplit

import (
	"regexp/syntax"
	"slices"
	"unicode"
	"unicode/utf8"
)

// parse parses pattern as regexp.Compile does.
func parse(pattern string) (*syntax.Regexp, bool) {
	re, err := syntax.Parse(pattern, syntax.Perl)
	return re, err == nil
}

// exact returns the string re matches if re is a usable literal.
func exact(re *syntax.Regexp) (string, bool) {
	if re.Op != syntax.OpLiteral || re.Flags&syntax.FoldCase != 0 || slices.Contains(re.Rune, utf8.RuneError) {
		return "", false
	}
	return string(re.Rune), true
}

// Literal reports whether pattern matches just a literal string, such as
// "foo", or the literal ignoring case, such as "(?i)foo".  If so, it returns
// the literal and whether case is ignored.
func Literal(pattern string) (string, bool, bool) {
	re, ok := parse(pattern)
	if !ok || re.Op != syntax.OpLiteral || slices.Contains(re.Rune, utf8.RuneError) {
		return "", false, false
	}
	return string(re.Rune), re.Flags&syntax.FoldCase != 0, true
}

// OddFoldVariants returns the case variants of the letters in literal whose
// UTF-8 encodings have a different length (e.g., the Kelvin sign for "k"),
// which a byte-by-byte case-insensitive comparison doesn't match.
func OddFoldVariants(literal string) []string {
	var odd []string
	for _, r := range literal {
		for f := unicode.SimpleFold(r); f != r; f = unicode.SimpleFold(f) {
			if utf8.RuneLen(f) != utf8.RuneLen(r) && !slices.Contains(odd, string(f)) {
				odd = append(odd, string(f))
			}
		}
	}
	return odd
}

// Prefix returns the literal that every string pattern matches starts with,
// or "" if there isn't one.
func Prefix(pattern string) string {
	re, ok := parse(pattern)
	if !ok {
		return ""
	}
	re = re.Simplify()
	if re.Op == syntax.OpConcat && len(re.Sub) >= 2 && re.Sub[0].Op == syntax.OpBeginText {
		if lit, ok := exact(re.Sub[1]); ok {
			return lit
		}
	}
	return ""
}

// StringMatch returns the operation ("equal", "prefix", "suffix", or
// "contains") and literal equivalent to matching pattern, if there is one.
// Patterns of the forms lit, ^lit, lit$, and ^lit$ qualify, as do those with
// .* before or after lit.
func StringMatch(pattern string) (string, string, bool) {
	re, ok := parse(pattern)
	if !ok {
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
	lit, ok := exact(subs[0])
	if !ok {
		return "", "", false
	}
	var op string
	switch {
	case begin && end:
		// XXX This could be == if a match of a value that isn't a string
		// were a type mismatch, as a comparison is, rather than false.
		op = "equal"
	case begin:
		op = "prefix"
	case end:
		op = "suffix"
	default:
		op = "contains"
	}
	return op, lit, true
}

// isAnyStar reports whether re is .*, where . must match newline if nl is true.
func isAnyStar(re *syntax.Regexp, nl bool) bool {
	if re.Op != syntax.OpStar {
		return false
	}
	op := re.Sub[0].Op
	return op == syntax.OpAnyChar || !nl && op == syntax.OpAnyCharNotNL
}

// Required returns the longest literal that every string pattern matches
// contains, or "" if there isn't one.  Testing for it is much cheaper than
// running the regexp, and the regexp engine doesn't do it when the pattern
// doesn't start with a literal (as a LIKE pattern such as '%foo%bar%'
// doesn't).
func Required(pattern string) string {
	re, ok := parse(pattern)
	if !ok {
		return ""
	}
	var longest string
	for _, lit := range required(re, nil) {
		if len(lit) > len(longest) {
			longest = lit
		}
	}
	return longest
}

// required appends to lits the usable literals that every match of re
// contains.
func required(re *syntax.Regexp, lits []string) []string {
	switch re.Op {
	case syntax.OpLiteral:
		if lit, ok := exact(re); ok {
			lits = append(lits, lit)
		}
	case syntax.OpConcat:
		for _, sub := range re.Sub {
			lits = required(sub, lits)
		}
	case syntax.OpCapture, syntax.OpPlus:
		lits = required(re.Sub[0], lits)
	case syntax.OpRepeat:
		if re.Min > 0 {
			lits = required(re.Sub[0], lits)
		}
	}
	return lits
}
