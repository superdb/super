package bsup

import (
	"bytes"
	"strings"
	"testing"
	"unicode/utf8"

	"github.com/stretchr/testify/require"
	"github.com/superdb/super"
)

func TestZoneMapTruncateString(t *testing.T) {
	const n = maxZoneMapBytes
	a := func(n int) string { return strings.Repeat("a", n) }
	maxRunes := func(n int) string { return strings.Repeat("\U0010FFFF", n) }
	cases := []struct {
		name, in, min, max string
	}{
		{"short", "abc", "abc", "abc"},
		{"at limit", a(n), a(n), a(n)},
		{"long", a(n + 36), a(n), a(n-1) + "b"},
		{"rune at limit", a(n-1) + "é" + "x", a(n - 1), a(n-2) + "b"},
		{"max rune", a(n-4) + "\U0010FFFF" + "x", a(n-4) + "\U0010FFFF", a(n-5) + "b"},
		{"before surrogates", a(n-3) + "퟿" + "x", a(n-3) + "퟿", a(n-3) + ""},
		{"all max runes", maxRunes(n/4 + 4), maxRunes(n / 4), maxRunes(n/4 + 4)},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			min := super.DecodeString(truncateMin(super.NewString(c.in)).Bytes())
			max := super.DecodeString(truncateMax(super.NewString(c.in)).Bytes())
			require.Equal(t, c.min, min)
			require.Equal(t, c.max, max)
			require.True(t, utf8.ValidString(min) && utf8.ValidString(max))
			require.LessOrEqual(t, min, c.in)
			require.GreaterOrEqual(t, max, c.in)
		})
	}
}

func TestZoneMapTruncateBytes(t *testing.T) {
	const n = maxZoneMapBytes
	r := func(b byte, n int) []byte { return bytes.Repeat([]byte{b}, n) }
	cat := func(bs ...[]byte) []byte { return bytes.Join(bs, nil) }
	cases := []struct {
		name         string
		in, min, max []byte
	}{
		{"short", []byte{1, 2}, []byte{1, 2}, []byte{1, 2}},
		{"long", r(1, n+36), r(1, n), cat(r(1, n-1), []byte{2})},
		{"0xff at limit", cat(r(1, n-1), r(0xff, 10)), cat(r(1, n-1), []byte{0xff}), cat(r(1, n-2), []byte{2})},
		{"all 0xff", r(0xff, n+36), r(0xff, n), r(0xff, n+36)},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			min := super.DecodeBytes(truncateMin(super.NewBytes(c.in)).Bytes())
			max := super.DecodeBytes(truncateMax(super.NewBytes(c.in)).Bytes())
			require.Equal(t, c.min, []byte(min))
			require.Equal(t, c.max, []byte(max))
			require.LessOrEqual(t, bytes.Compare(min, c.in), 0)
			require.GreaterOrEqual(t, bytes.Compare(max, c.in), 0)
		})
	}
}
