package spqflags

import (
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestArgs(t *testing.T) {
	tests := []struct {
		flags    []string
		expected []string
		strerror string
	}{
		{nil, []string{"-static", "-s"}, ""},
		{[]string{"-dynamic"}, []string{"-dynamic", "-s"}, ""},
		{[]string{"-superfused"}, []string{"-static", "-s", "-superfused"}, ""},
		{[]string{"-superfused", "-S", "-dynamic"}, []string{"-dynamic", "-S", "-superfused"}, ""},
		{[]string{"-f=csv"}, []string{"-static", "-f=csv"}, ""},
		{[]string{"-J"}, []string{"-static", "-J"}, ""},
		{[]string{"-superfused", "-f=csv"}, []string{"-static", "-f=csv", "-superfused"}, ""},
		{[]string{"-static"}, nil, `flag "-static" is the default and should be omitted`},
		{[]string{"-s"}, nil, `flag "-s" is the default and should be omitted`},
		{[]string{"-S", "-J"}, nil, `flags "-S" and "-J" cannot both be given (each sets the output format)`},
		{[]string{"-dynamic", "-dynamic"}, nil, `flags "-dynamic" and "-dynamic" cannot both be given (each sets the type checking)`},
		{[]string{"-o=out.sup"}, nil, `unsupported flag "-o=out.sup" (supported flags are -dynamic, -S, -j, -J, -f=csv, -f=line, -f=tsv, -superfused)`},
		{[]string{"-f", "csv"}, nil, `unsupported flag "-f" (supported flags are -dynamic, -S, -j, -J, -f=csv, -f=line, -f=tsv, -superfused)`},
	}
	for _, tc := range tests {
		args, err := Args(tc.flags)
		if tc.strerror != "" {
			assert.EqualError(t, err, tc.strerror, "flags %q", tc.flags)
			continue
		}
		require.NoError(t, err, "flags %q", tc.flags)
		assert.Equal(t, tc.expected, args, "flags %q", tc.flags)
	}
}

func TestDefaults(t *testing.T) {
	args, err := Args(nil)
	require.NoError(t, err)
	assert.Equal(t, Defaults, args)
}
