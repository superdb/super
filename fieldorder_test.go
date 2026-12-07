package super_test

import (
	"fmt"
	"math/rand"
	"slices"
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
	"github.com/superdb/super"
	"github.com/superdb/super/sup"
)

func TestFuserFieldOrder(t *testing.T) {
	cases := []struct {
		types    []string
		expected string
	}{
		// Field orders that agree are preserved.
		{[]string{"{b:int64,a:int64}", "{b:int64,a:int64,c:int64|missing}"}, "{b:int64,a:int64,c:int64|missing}"},
		{[]string{"{x:int64,y:int64}", "{y:int64,z:int64}"}, "{x:int64|missing,y:int64,z:int64|missing}"},
		// Nested records and records in containers and unions.
		{[]string{"{r:{z:int64,y:int64}}", "{r:{z:string}}"}, "{r:{z:int64|string,y:int64|missing}}"},
		{[]string{"[{b:int64,a:int64}]", "[{b:int64}]"}, "[{b:int64,a:int64|missing}]"},
		{[]string{"{b:int64,a:int64}|string", "{b:int64}"}, "string|{b:int64,a:int64|missing}"},
		// The majority order wins.
		{[]string{"{a:int64,b:int64}", "{b:int64,a:int64,c:int64}", "{b:int64,a:int64,d:int64}"}, "{b:int64,a:int64,c:int64|missing,d:int64|missing}"},
		// Orders that don't conflict are preserved even when Copeland
		// score alone would put a field that beats more fields first.
		{[]string{"{a:int64,r:int64,key:int64}", "{r:int64,s:int64,r2:int64,key:int64}"}, "{a:int64|missing,r:int64,s:int64|missing,r2:int64|missing,key:int64}"},
		// A field isn't penalized for losing to a field already placed.
		{[]string{"{x:int64,y:int64}", "{z:int64}"}, "{x:int64|missing,y:int64|missing,z:int64|missing}"},
		// Orders that agree but don't determine a single order are
		// ranked by score.
		{[]string{"{b:int64,c:int64}", "{a:int64}"}, "{b:int64|missing,a:int64|missing,c:int64|missing}"},
		// Ties and cycles are broken by Copeland score, then net margin,
		// and then name.
		{[]string{"{a:int64,b:int64}", "{b:int64,a:int64}"}, "{a:int64,b:int64}"},
		{[]string{"{a:int64,b:int64}", "{b:int64,c:int64}", "{c:int64,a:int64}"}, "{a:int64|missing,b:int64|missing,c:int64|missing}"},
		{[]string{"{c:int64}", "{a:int64}", "{b:int64}"}, "{a:int64|missing,b:int64|missing,c:int64|missing}"},
	}
	for _, c := range cases {
		t.Run(c.expected, func(t *testing.T) {
			// Every permutation of the input types yields the same type.
			for _, perm := range permutations(c.types) {
				sctx := super.NewContext()
				fuser := super.NewFuser(sctx)
				for _, s := range perm {
					typ, err := sup.ParseType(sctx, s)
					require.NoError(t, err)
					fuser.Fuse(typ)
				}
				require.Equal(t, c.expected, sup.FormatType(fuser.SuperType()), "input order %v", perm)
			}
		})
	}
}

// TestFuserFieldOrderRandom checks on random record types that the supertype
// preserves the field orders of fused types that agree, whether or not the
// orders determine a single order, and that it doesn't depend on the order
// in which types are fused, whether or not their orders agree.
func TestFuserFieldOrderRandom(t *testing.T) {
	r := rand.New(rand.NewSource(1))
	for range 500 {
		n := 1 + r.Intn(12)
		order := r.Perm(n)
		agree := r.Intn(4) != 0
		var types []string
		var orders [][]string
		for range 1 + r.Intn(4) {
			if !agree {
				order = r.Perm(n)
			}
			// A random subsequence of order.
			var names, fields []string
			for _, i := range order {
				if r.Intn(4) != 0 {
					name := fmt.Sprintf("f%02d", i)
					names = append(names, name)
					fields = append(fields, name+":int64")
				}
			}
			orders = append(orders, names)
			types = append(types, "{"+strings.Join(fields, ",")+"}")
		}
		var expected string
		for range 3 {
			r.Shuffle(len(types), func(i, j int) { types[i], types[j] = types[j], types[i] })
			sctx := super.NewContext()
			fuser := super.NewFuser(sctx)
			for _, s := range types {
				typ, err := sup.ParseType(sctx, s)
				require.NoError(t, err)
				fuser.Fuse(typ)
			}
			typ := fuser.SuperType()
			if expected == "" {
				expected = sup.FormatType(typ)
			}
			require.Equal(t, expected, sup.FormatType(typ), "types %v", types)
			if !agree {
				continue
			}
			var names []string
			if rec, ok := typ.(*super.TypeRecord); ok {
				for _, f := range rec.Fields {
					names = append(names, f.Name)
				}
			}
			for _, o := range orders {
				// o is a subsequence of names.
				names := slices.DeleteFunc(slices.Clone(names), func(s string) bool { return !slices.Contains(o, s) })
				require.Equal(t, fmt.Sprint(o), fmt.Sprint(names), "types %v", types)
			}
		}
	}
}

func permutations(s []string) [][]string {
	if len(s) <= 1 {
		return [][]string{s}
	}
	var out [][]string
	for i := range s {
		rest := append(append([]string{}, s[:i]...), s[i+1:]...)
		for _, p := range permutations(rest) {
			out = append(out, append([]string{s[i]}, p...))
		}
	}
	return out
}
