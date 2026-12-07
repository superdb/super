package order

import (
	"strings"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestParseSortKeys(t *testing.T) {
	tests := []struct {
		in       string
		expected string
		strerror string
	}{
		{"", "[]", ""},
		{"ts", "[ts:asc]", ""},
		{"ts:desc", "[ts:desc]", ""},
		{"a.b:desc,c", "[a.b:desc c:asc]", ""},
		{"a,b:desc", "[a:asc b:desc]", ""},
		{"a:asc,b:desc,c:asc", "[a:asc b:desc c:asc]", ""},
		{"this", "[this:asc]", ""},
		{"a:up", "", "unknown order: up"},
		{"a:asc:desc", "", `only one order allowed for sort key "a:asc:desc"`},
		{"a,,b", "", `missing field in sort key "a,,b"`},
	}
	for _, tc := range tests {
		keys, err := ParseSortKeys(tc.in)
		if tc.strerror != "" {
			assert.EqualError(t, err, tc.strerror, "input %q", tc.in)
			continue
		}
		require.NoError(t, err, "input %q", tc.in)
		var s []string
		for _, k := range keys {
			s = append(s, k.String())
		}
		assert.Equal(t, tc.expected, "["+strings.Join(s, " ")+"]", "input %q", tc.in)
	}
}
