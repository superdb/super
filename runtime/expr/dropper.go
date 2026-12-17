package expr

import (
	"slices"

	"github.com/superdb/super"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/vector"
)

// Dropper drops one or more fields in a record.  If it drops all fields of a
// top-level record, the record is replaced by an empty record.  If it drops all
// fields of a nested record, the nested record is dropped.  The keys of a map
// with string keys are dropped like fields but a map that loses all of its
// keys remains an (empty) map.  If any type in a union can have the fields, the
// values of the union are taken out of it and each is treated as above.
// Dropper does not modify other values.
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
	if union, ok := vector.Under(vec).(*vector.Union); ok && d.fm.canDropFrom(union.Typ) {
		return vector.Apply(vector.ApplyNone, d.eval, union.Dynamic())
	}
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
		return vector.Apply(vector.ApplyNone, func(vecs ...vector.Any) vector.Any {
			if vecs[0].Type() == super.TypeNone {
				// Dropped all fields.
				return vector.NewRecord(d.sctx.MustLookupTypeRecord(nil), nil, vecs[0].Len())
			}
			return vecs[0]
		}, vec2)
	}
	return vec
}

// drop drops the fields in fm from val.  It returns false if val has none of
// them.  Otherwise, it returns a vector that's a Dynamic if taking values out
// of a union leaves them with different types and that has a plain none for
// each record whose fields were all dropped.
func (d *Dropper) drop(val vector.Any, fm fieldsMap) (vector.Any, bool) {
	switch val := vector.Under(val).(type) {
	case *vector.Record:
		fields := super.TypeRecordOf(val.Type()).Fields
		vecs := slices.Clone(val.Fields)
		var changed bool
		for i, f := range fields {
			ff, ok := fm[f.Name]
			if !ok {
				continue
			}
			if ff == nil {
				vecs[i] = vector.NewNone(val.Len())
				changed = true
			} else if vec, ok := d.drop(vecs[i], ff); ok {
				vecs[i] = vec
				changed = true
			}
		}
		if !changed {
			return nil, false
		}
		return d.newRecord(fields, vecs, val.Len()), true
	case *vector.Union:
		if !fm.canDropFrom(val.Typ) {
			return nil, false
		}
		return vector.Apply(vector.ApplyNone, func(vecs ...vector.Any) vector.Any {
			if vec, ok := d.drop(vecs[0], fm); ok {
				return vec
			}
			return vecs[0]
		}, val.Dynamic()), true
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
			if newVec.Type() == super.TypeNone {
				return vector.NewNone(val.Len()), true
			}
			return vector.NewConst(newVec, val.Len()), true
		}
	}
	return nil, false
}

// newRecord returns a record with the names of fields and the values of vecs,
// less any field whose value is a plain none or missing, which only a union can
// hold in a record.  If no fields remain, the record is a plain none.
func (d *Dropper) newRecord(fields []super.Field, vecs []vector.Any, n uint32) vector.Any {
	// Append length so this still works when no fields remain.
	vecs = append(vecs, vector.NewNull(n))
	return vector.Apply(vector.ApplyNone, func(vecs ...vector.Any) vector.Any {
		n := vecs[len(vecs)-1].Len()
		var outFields []super.Field
		var outVecs []vector.Any
		for i, f := range fields {
			typ := vecs[i].Type()
			if isAbsent(typ) {
				continue
			}
			outFields = append(outFields, super.NewField(f.Name, typ))
			outVecs = append(outVecs, vecs[i])
		}
		if len(outVecs) == 0 {
			return vector.NewNone(n)
		}
		return vector.NewRecord(d.sctx.MustLookupTypeRecord(outFields), outVecs, n)
	}, vecs...)
}

// isAbsent returns true if typ is the type of a value taken out of a union that
// means there's no value.
func isAbsent(typ super.Type) bool {
	return typ == super.TypeNone || typ == super.TypeMissing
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

// canDropFrom returns true if a value of type typ can have any of the fields in
// f.  A map with string keys can have any field.
func (f fieldsMap) canDropFrom(typ super.Type) bool {
	switch typ := super.TypeUnder(typ).(type) {
	case *super.TypeRecord:
		return slices.ContainsFunc(typ.Fields, func(field super.Field) bool {
			ff, ok := f[field.Name]
			return ok && (ff == nil || ff.canDropFrom(field.Type))
		})
	case *super.TypeUnion:
		return slices.ContainsFunc(typ.Types, f.canDropFrom)
	case *super.TypeMap:
		return super.TypeUnder(typ.KeyType) == super.TypeString
	}
	return false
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
		out, ok := d.drop(vector.Pick(m.Values, offs), fm[key])
		if !ok {
			continue
		}
		vals := newEntries(out)
		for k, off := range offs {
			src := len(srcs)
			if tag, _ := vals.at(uint32(k)); isAbsent(vals.vecs[tag].Type()) {
				src = -1
			}
			replaced[off] = ref{src, uint32(k)}
		}
		srcs = append(srcs, out)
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
