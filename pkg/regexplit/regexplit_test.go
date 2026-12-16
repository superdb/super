package regexplit

import (
	"testing"

	"github.com/stretchr/testify/require"
)

func TestRequired(t *testing.T) {
	for _, c := range []struct{ pattern, lit string }{
		{"abc", "abc"},
		{"(?s)^.*?foo.*?barbaz.*?$", "barbaz"},
		{"[a-z]+foo", "foo"},
		{"(xy)+z", "xy"},
		{"x{2,}yyy", "yyy"},
		{"(ab)?c", "c"},
		{"ab|cd", ""},
		{"(ab)*", ""},
		{"x{0,3}", ""},
		{"(?i)abc", ""},
		{"a\\x{FFFD}b", ""},
	} {
		require.Equal(t, c.lit, Required(c.pattern), c.pattern)
	}
}
