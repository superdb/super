package expr

import (
	"regexp"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
	"github.com/superdb/super/vector"
)

var matcherInputs = []string{
	"", "a", "abc", "xabcx", "ABC", "xAbCx", "foo\nbar", "\xff", "é", "É",
	"K", "k", "K", "xKx", "xbyc", "ababc", "\xffx",
}

// checkMatcher checks that m, applied by matchStrings, matches the strings in
// every kind of string vector (flat, View, Dict, and Const) as expected says.
func checkMatcher(t *testing.T, m StringMatcher, expected func(string) bool) {
	t.Helper()
	flat := vector.NewStringEmpty(0)
	for _, s := range matcherInputs {
		flat.Append(s)
	}
	n := uint32(len(matcherInputs))
	check := func(name string, vec vector.Any, slotOf func(uint32) string) {
		t.Helper()
		out := matchStrings(m, vec)
		require.Equal(t, vec.Len(), out.Len(), name)
		for i := range vec.Len() {
			s := slotOf(i)
			require.Equal(t, expected(s), vector.BoolValue(out, i), "%s: %q", name, s)
		}
	}
	check("flat", flat, func(i uint32) string { return matcherInputs[i] })
	// A view in reverse order.
	index := make([]uint32, n)
	for i := range n {
		index[i] = n - 1 - i
	}
	check("view", vector.NewView(flat, index), func(i uint32) string { return matcherInputs[n-1-i] })
	// A dict with each value used twice.
	dictIndex := make([]byte, 2*n)
	counts := make([]uint32, n)
	for i := range 2 * n {
		dictIndex[i] = byte(i % n)
		counts[i%n]++
	}
	check("dict", vector.NewDict(flat, dictIndex, counts), func(i uint32) string { return matcherInputs[i%n] })
	for _, s := range matcherInputs {
		check("const", vector.NewConstString(s, 3), func(uint32) string { return s })
	}
}

func TestRegexpMatcher(t *testing.T) {
	// Patterns that take each path of NewRegexpMatcher: the regexp engine,
	// a literal, a case-insensitive ASCII literal, a case-insensitive literal
	// that needs full case folding, and one with odd fold variants (Kelvin
	// sign for k).  Then the regexp engine after a required literal, and
	// with a U+FFFD that matches invalid UTF-8 and so can't be required.
	for _, p := range []string{"^a.*c$", "abc", "(?i)abc", "(?i)é", "(?i)k", "(?s)foo.bar",
		"(?s)^.*?b.*?c.*?$", "(ab)+c", "[a-z]?\\x{FFFD}x"} {
		re := regexp.MustCompile(p)
		t.Run(p, func(t *testing.T) {
			checkMatcher(t, NewRegexpMatcher(re), re.MatchString)
		})
	}
}

func TestContainsMatcher(t *testing.T) {
	checkMatcher(t, NewContainsMatcher("bc"), func(s string) bool {
		return regexp.MustCompile("bc").MatchString(s)
	})
}

func TestLiteralMatchers(t *testing.T) {
	checkMatcher(t, NewEqualMatcher("abc"), func(s string) bool { return s == "abc" })
	checkMatcher(t, NewPrefixMatcher("ab"), func(s string) bool { return strings.HasPrefix(s, "ab") })
	checkMatcher(t, NewSuffixMatcher("bc"), func(s string) bool { return strings.HasSuffix(s, "bc") })
}
