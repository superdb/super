package expr

import (
	"encoding/binary"
	"slices"

	"github.com/superdb/super"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vbuild"
)

// stringKeyedMap returns vec as a map if it's a map with string keys.
func stringKeyedMap(vec vector.Any) (*vector.Map, bool) {
	if vector.Under(vec).Kind() != vector.KindMap {
		return nil, false
	}
	m, ok := vector.PushViewOrConst(vector.Under(vec)).(*vector.Map)
	if !ok || super.TypeUnder(m.Typ.KeyType) != super.TypeString {
		return nil, false
	}
	return m, true
}

// entries holds the values of a vector as the values of each of its types
// (i.e., the members of a union) so that values of different types can be
// combined.
type entries struct {
	vecs []vector.Any
	tags []uint32
	idxs []uint32
}

func newEntries(vec vector.Any) *entries {
	// Look under a named type only for a union or dynamic so the values of
	// other named types keep their types.
	under := vector.Under(vec)
	if view, ok := under.(*vector.View); ok {
		if _, ok := view.Any.(*vector.Union); ok {
			under = vector.Pick(view.Any, view.Index)
		}
	}
	switch under.(type) {
	case *vector.Union, *vector.Dynamic:
		vec = vector.Deunion(under)
	}
	if d, ok := vec.(*vector.Dynamic); ok {
		return &entries{vecs: d.Values, tags: d.Tags, idxs: d.ForwardTagMap()}
	}
	return &entries{vecs: []vector.Any{vec}}
}

func (e *entries) at(slot uint32) (uint32, uint32) {
	if e.tags == nil {
		return 0, slot
	}
	return e.tags[slot], e.idxs[slot]
}

// valuesBuilder builds a vector from values picked from the vectors of a set
// of entries.
type valuesBuilder struct {
	vecs []vector.Any
	tags []uint32
	idxs [][]uint32
}

// add adds the vectors of e and returns the base tag for them.
func (b *valuesBuilder) add(e *entries) uint32 {
	base := uint32(len(b.vecs))
	b.vecs = append(b.vecs, e.vecs...)
	for range e.vecs {
		b.idxs = append(b.idxs, nil)
	}
	return base
}

func (b *valuesBuilder) append(tag, idx uint32) {
	b.tags = append(b.tags, tag)
	b.idxs[tag] = append(b.idxs[tag], idx)
}

// build returns the values, which are a union if they have more than one
// type, or an empty vector of type typ if there are none.
func (b *valuesBuilder) build(sctx *super.Context, typ super.Type) vector.Any {
	var tags []uint32
	var vecs []vector.Any
	remap := make([]uint32, len(b.vecs))
	for k, vec := range b.vecs {
		if len(b.idxs[k]) == 0 {
			continue
		}
		remap[k] = uint32(len(vecs))
		vecs = append(vecs, vector.Pick(vec, b.idxs[k]))
	}
	switch len(vecs) {
	case 0:
		return vector.NewEmpty(typ)
	case 1:
		return vecs[0]
	}
	tags = make([]uint32, len(b.tags))
	for i, tag := range b.tags {
		tags[i] = remap[tag]
	}
	out := vbuild.MergeSameTypesInDynamic(vector.NewDynamic(tags, vecs))
	if d, ok := out.(*vector.Dynamic); ok {
		return vector.NewUnionFromDynamic(sctx, d)
	}
	return out
}

// mapToRecords returns the values of m as records whose fields are the
// map's keys (e.g., for spreading a map into a record), which is a dynamic
// if the maps have different keys or values of different types.
func mapToRecords(sctx *super.Context, m *vector.Map) vector.Any {
	n := m.Len()
	vals := newEntries(m.Values)
	type group struct {
		names []string
		tags  []uint32
		idxs  [][]uint32
		count uint32
	}
	var groups []*group
	sigs := map[string]uint32{}
	rowTags := make([]uint32, n)
	keyVec := vector.Under(m.Keys)
	var sig []byte
	var names []string
	var tags, idxs []uint32
	seen := map[string]struct{}{}
	for i := range n {
		sig, names, tags, idxs = sig[:0], names[:0], tags[:0], idxs[:0]
		clear(seen)
		for off := m.Offsets[i]; off < m.Offsets[i+1]; off++ {
			name := vector.StringValue(keyVec, off)
			if _, ok := seen[name]; ok {
				// A map shouldn't have duplicate keys but keep only
				// the first if it does.
				continue
			}
			seen[name] = struct{}{}
			tag, idx := vals.at(off)
			names = append(names, name)
			tags = append(tags, tag)
			idxs = append(idxs, idx)
			sig = binary.AppendUvarint(sig, uint64(len(name)))
			sig = append(sig, name...)
			sig = binary.AppendUvarint(sig, uint64(tag))
		}
		k, ok := sigs[string(sig)]
		if !ok {
			k = uint32(len(groups))
			sigs[string(sig)] = k
			groups = append(groups, &group{
				names: slices.Clone(names),
				tags:  slices.Clone(tags),
				idxs:  make([][]uint32, len(names)),
			})
		}
		g := groups[k]
		for j, idx := range idxs {
			g.idxs[j] = append(g.idxs[j], idx)
		}
		g.count++
		rowTags[i] = k
	}
	recs := make([]vector.Any, len(groups))
	for k, g := range groups {
		fields := make([]super.Field, len(g.names))
		fieldVecs := make([]vector.Any, len(g.names))
		for j, name := range g.names {
			fieldVecs[j] = vector.Pick(vals.vecs[g.tags[j]], g.idxs[j])
			fields[j] = super.NewField(name, fieldVecs[j].Type())
		}
		recs[k] = vector.NewRecord(sctx.MustLookupTypeRecord(fields), fieldVecs, g.count)
	}
	if len(recs) == 1 {
		return recs[0]
	}
	return vector.NewDynamic(rowTags, recs)
}

// putMap returns the maps of m with the keys in names, which are distinct,
// set to the values in vecs, as the put operator does for the fields of a
// record.  A key whose value is a plain none is deleted.
func putMap(sctx *super.Context, m *vector.Map, names []string, vecs []vector.Any) vector.Any {
	n := m.Len()
	var b valuesBuilder
	old := newEntries(m.Values)
	oldBase := b.add(old)
	news := make([]*entries, len(vecs))
	newBase := make([]uint32, len(vecs))
	for k, vec := range vecs {
		news[k] = newEntries(vec)
		newBase[k] = b.add(news[k])
	}
	keys := vector.NewStringEmpty(0)
	offsets := make([]uint32, 1, n+1)
	set := make([]bool, len(names))
	index := make(map[string]int, len(names))
	for k, name := range names {
		index[name] = k
	}
	keyVec := vector.Under(m.Keys)
	put := func(k int, slot uint32) {
		tag, idx := news[k].at(slot)
		if news[k].vecs[tag].Type() == super.TypeNone {
			return
		}
		keys.Append(names[k])
		b.append(newBase[k]+tag, idx)
	}
	for i := range n {
		clear(set)
		for off := m.Offsets[i]; off < m.Offsets[i+1]; off++ {
			name := vector.StringValue(keyVec, off)
			if k, ok := index[name]; ok {
				// Replace the value in place as for a record field.
				if !set[k] {
					set[k] = true
					put(k, i)
				}
				continue
			}
			tag, idx := old.at(off)
			keys.Append(name)
			b.append(oldBase+tag, idx)
		}
		for k := range names {
			if !set[k] {
				put(k, i)
			}
		}
		offsets = append(offsets, keys.Len())
	}
	values := b.build(sctx, m.Values.Type())
	return newMapLike(sctx, m, offsets, keys, values)
}

// newMapLike returns a map with the key type of m, whose key type is string
// or a named string type, with keys, values, and offsets.
func newMapLike(sctx *super.Context, m *vector.Map, offsets []uint32, keys *vector.String, values vector.Any) vector.Any {
	var keyVec vector.Any = keys
	switch t := m.Typ.KeyType.(type) {
	case *super.TypeNamed:
		keyVec = vector.NewNamed(t, keys)
	case *super.TypeRef:
		keyVec = vector.NewRef(t, keys)
	}
	typ := sctx.LookupTypeMap(m.Typ.KeyType, values.Type())
	return vector.NewMap(typ, offsets, keyVec, values)
}

// mapKeys returns the keys of the entries of m.
func mapKeys(m *vector.Map) []string {
	keys := make([]string, m.Offsets[len(m.Offsets)-1])
	keyVec := vector.Under(m.Keys)
	for off := range keys {
		keys[off] = vector.StringValue(keyVec, uint32(off))
	}
	return keys
}

// rebuildMap returns a map with m's key type whose entries have the keys in
// keys, the values given by tags and idxs (the slot idxs[k] of the vector
// srcs[tags[k]]), and the per-row offsets in offsets.
func rebuildMap(sctx *super.Context, m *vector.Map, offsets []uint32, keys []string, srcs []vector.Any, tags, idxs []uint32) vector.Any {
	var b valuesBuilder
	var bases []uint32
	var ents []*entries
	for _, src := range srcs {
		e := newEntries(src)
		ents = append(ents, e)
		bases = append(bases, b.add(e))
	}
	for k := range tags {
		tag, idx := ents[tags[k]].at(idxs[k])
		b.append(bases[tags[k]]+tag, idx)
	}
	keyVec := vector.NewStringEmpty(0)
	for _, key := range keys {
		keyVec.Append(key)
	}
	return newMapLike(sctx, m, offsets, keyVec, b.build(sctx, m.Values.Type()))
}
