package expr

import (
	"github.com/superdb/super"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/vector"
)

// Dropper drops one or more fields in a record.  If it drops all fields of a
// top-level record, the record is replaced by an empty record.  If it drops all
// fields of a nested record, the nested record is dropped.  The keys of a map
// with string keys are dropped like fields but a map that loses all of its
// keys remains an (empty) map.  Dropper does not modify other values.
type Dropper struct {
	sctx   *super.Context
	defuse *SuperDefuse
	fm     fieldsMap
}

func NewDropper(sctx *super.Context, fields field.List) *Dropper {
	fm := fieldsMap{}
	for _, f := range fields {
		fm.Add(f)
	}
	return &Dropper{sctx, NewSuperDefuse(sctx), fm}
}

func (d *Dropper) Eval(vec vector.Any) vector.Any {
	return vector.Apply(vector.ApplyNone, d.eval, d.defuse.Eval(vec))
}

func (d *Dropper) eval(vecs ...vector.Any) vector.Any {
	vec := vecs[0]
	if m, ok := stringKeyedMap(vec); ok {
		if vec2, ok := d.dropMap(m, d.fm); ok {
			return vec2
		}
		return vec
	}
	if vec.Type().Kind() != super.RecordKind {
		return vec
	}
	if vec2, ok := d.drop(vec, d.fm); ok {
		if vec2 == nil {
			// Dropped all fields.
			return vector.NewRecord(d.sctx.MustLookupTypeRecord(nil), nil, vec.Len())
		}
		return vec2
	}
	return vec
}

// drop drops the fields in fm from vec.  It returns nil, false if vec is not a
// record or no fields were dropped; nil, true if all fields were dropped; and
// non-nil, true if some fields were dropped or modified.
func (d *Dropper) drop(val vector.Any, fm fieldsMap) (vector.Any, bool) {
	switch val := vector.Under(val).(type) {
	case *vector.Record:
		var vecFields []vector.Any
		var typFields []super.Field
		var changed bool
		for i, f := range super.TypeRecordOf(val.Type()).Fields {
			valField := val.Fields[i]
			if ff, ok := fm[f.Name]; ok {
				if ff == nil {
					// Drop field.
					changed = true
					continue
				}
				if val, ok := d.drop(valField, ff); ok {
					changed = true
					if val == nil {
						// Drop field since we dropped all its subfields.
						continue
					}
					// Substitute modified field.
					vecFields = append(vecFields, val)
					typFields = append(typFields, super.NewField(f.Name, val.Type()))
					continue
				}
			}
			// Keep field.
			vecFields = append(vecFields, valField)
			typFields = append(typFields, super.NewField(f.Name, valField.Type()))
		}
		if !changed {
			return nil, false
		}
		if len(vecFields) == 0 {
			return nil, true
		}
		typ := d.sctx.MustLookupTypeRecord(typFields)
		return vector.NewRecord(typ, vecFields, val.Len()), true
	case *vector.Map:
		if m, ok := stringKeyedMap(val); ok {
			return d.dropMap(m, fm)
		}
	case *vector.Dict:
		if newVec, ok := d.drop(val.Any, fm); ok {
			return vector.NewDict(newVec, val.Index, val.Counts), true
		}
	case *vector.View:
		if newVec, ok := d.drop(val.Any, fm); ok {
			return vector.Pick(newVec, val.Index), true
		}
	case *vector.Const:
		if newVec, ok := d.drop(val.Any, fm); ok {
			if newVec == nil {
				return nil, true
			}
			return vector.NewConst(newVec, val.Len()), true
		}
	}
	return val, false
}

type fieldsMap map[string]fieldsMap

func (f fieldsMap) Add(path field.Path) {
	if len(path) == 1 {
		f[path[0]] = nil
	} else if len(path) > 1 {
		ff, ok := f[path[0]]
		if ff == nil {
			if ok {
				return
			}
			ff = fieldsMap{}
			f[path[0]] = ff
		}
		ff.Add(path[1:])
	}
}

// dropMap drops the keys in fm from the maps of m, dropping fields from (or
// keys from) the values of the keys with nested fields in fm.  It returns
// nil, false if no keys were dropped or modified.  Unlike for a record, a
// map with no keys left remains an empty map.
func (d *Dropper) dropMap(m *vector.Map, fm fieldsMap) (vector.Any, bool) {
	keys := mapKeys(m)
	// nested holds, for each key with nested fields to drop, the offsets of
	// its entries.
	nested := map[string][]uint32{}
	var changed bool
	for off, key := range keys {
		if ff, ok := fm[key]; ok {
			changed = true
			if ff != nil {
				nested[key] = append(nested[key], uint32(off))
			}
		}
	}
	if !changed {
		return nil, false
	}
	// srcs[0] is m's values and srcs[k] for k > 0 is the result of dropping
	// fields from the values of the entries of a key with nested fields.
	srcs := []vector.Any{m.Values}
	// replaced maps an offset to its source and slot in it or to a dropped
	// entry (whose source is -1).
	type ref struct {
		src int
		idx uint32
	}
	replaced := map[uint32]ref{}
	for key, offs := range nested {
		// Drop from each type of the values (e.g., each record type of
		// a union) separately.
		vals := newEntries(vector.Pick(m.Values, offs))
		partSrc := make([]int, len(vals.vecs))
		for tag, part := range vals.vecs {
			if part == nil {
				continue
			}
			out, ok := d.drop(part, fm[key])
			switch {
			case !ok:
				out = part
			case out == nil:
				partSrc[tag] = -1
				continue
			}
			partSrc[tag] = len(srcs)
			srcs = append(srcs, out)
		}
		for k, off := range offs {
			tag, idx := vals.at(uint32(k))
			replaced[off] = ref{partSrc[tag], idx}
		}
	}
	offsets := make([]uint32, 1, len(m.Offsets))
	var outKeys []string
	var tags, idxs []uint32
	for i := range m.Len() {
		for off := m.Offsets[i]; off < m.Offsets[i+1]; off++ {
			key := keys[off]
			if ff, ok := fm[key]; ok && ff == nil {
				continue
			}
			r, ok := replaced[off]
			if !ok {
				r = ref{0, off}
			} else if r.src < 0 {
				// All of the nested fields were dropped.
				continue
			}
			outKeys = append(outKeys, key)
			tags = append(tags, uint32(r.src))
			idxs = append(idxs, r.idx)
		}
		offsets = append(offsets, uint32(len(outKeys)))
	}
	return rebuildMap(d.sctx, m, offsets, outKeys, srcs, tags, idxs), true
}
