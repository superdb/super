package op

import (
	"slices"

	"github.com/superdb/super"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vhash"
)

// joinTables is the build side of a hash join.  Rows are grouped by the type
// of their key, with one joinTable per type.
type joinTables struct {
	// Tables to probe, by key type.  Rows with null keys have a table in
	// order but not here, since null keys never match, so outer joins emit
	// them as unmatched.
	byType map[super.Type]*joinTable
	order  []*joinTable // tables in creation order, so output is the same from run to run
}

// joinTable holds the build rows whose keys have one type.  Each distinct key
// is a group, identified by its vhash key ID, whose rows are listed in pull
// order
//
//	rows of {k:1} {k:2} {k:1} → keys 1 (ID 0), 2 (ID 1)
//	offsets = [0, 2, 3]
//	rows    = [0, 2, 1]       (group 0 is rows 0 and 2, group 1 is row 1)
type joinTable struct {
	hash    *vhash.Table
	vec     vector.Any // build rows with keys of this type
	offsets []uint32   // rows of group g are rows[offsets[g]:offsets[g+1]]
	rows    []uint32
	hits    []bool // whether each group matched, when probing for an outer join

	// Used only while building.
	vecs   []vector.Any
	keyIDs []uint32
}

func newJoinTables(vecs []vector.Any, key expr.Evaluator) *joinTables {
	ts := &joinTables{byType: map[super.Type]*joinTable{}}
	var nulls *joinTable
	for _, vec := range vecs {
		// Rip the keys by type (and union member) and pick the rows that
		// go with each.  Apply's output is unused, so a None stands in.
		vector.Apply(vector.ApplyRipUnions, func(vecs ...vector.Any) vector.Any {
			keys, rows := vecs[0], vecs[1]
			typ := keys.Type()
			t := ts.byType[typ]
			switch {
			case typ == super.TypeMissing:
				return vector.NewNone(keys.Len())
			case typ == super.TypeNull:
				if nulls == nil {
					nulls = newJoinTable(typ)
					ts.order = append(ts.order, nulls)
				}
				t = nulls
			case t == nil:
				t = newJoinTable(typ)
				ts.byType[typ] = t
				ts.order = append(ts.order, t)
			}
			keyIDs, _ := t.hash.FindOrInsert([]vector.Any{keys})
			t.keyIDs = append(t.keyIDs, keyIDs...)
			t.vecs = append(t.vecs, rows)
			return vector.NewNone(keys.Len())
		}, key.Eval(vec), &vector.NoRip{Any: vec})
	}
	for _, t := range ts.order {
		t.finish()
	}
	return ts
}

func newJoinTable(typ super.Type) *joinTable {
	return &joinTable{hash: vhash.NewTable([]super.Type{typ})}
}

// finish groups the rows by key ID, a counting sort that keeps each group's
// rows in pull order.
func (t *joinTable) finish() {
	t.vec = concatVecs(t.vecs)
	n := t.hash.Len()
	t.offsets = make([]uint32, n+1)
	for _, id := range t.keyIDs {
		t.offsets[id+1]++
	}
	for id := range n {
		t.offsets[id+1] += t.offsets[id]
	}
	next := slices.Clone(t.offsets[:n])
	t.rows = make([]uint32, len(t.keyIDs))
	for row, id := range t.keyIDs {
		t.rows[next[id]] = uint32(row)
		next[id]++
	}
	t.vecs, t.keyIDs = nil, nil
}

func (t *joinTable) group(id uint32) []uint32 {
	return t.rows[t.offsets[id]:t.offsets[id+1]]
}

// unmatched returns the rows of the groups that no probe row hit.
func (t *joinTable) unmatched() []uint32 {
	var index []uint32
	for id, hit := range t.hits {
		if !hit {
			index = append(index, t.group(uint32(id))...)
		}
	}
	return index
}

// concatVecs returns the concatenation of vecs as a Dynamic with one value
// per vector (or per value of a Dynamic vector) without copying them.
func concatVecs(vecs []vector.Any) vector.Any {
	if len(vecs) == 1 {
		return vecs[0]
	}
	var n uint32
	for _, vec := range vecs {
		n += vec.Len()
	}
	tags := make([]uint32, 0, n)
	var values []vector.Any
	for _, vec := range vecs {
		base := uint32(len(values))
		if d, ok := vec.(*vector.Dynamic); ok {
			for _, tag := range d.Tags {
				tags = append(tags, base+tag)
			}
			values = append(values, d.Values...)
			continue
		}
		for range vec.Len() {
			tags = append(tags, base)
		}
		values = append(values, vec)
	}
	return vector.NewDynamic(tags, values)
}
