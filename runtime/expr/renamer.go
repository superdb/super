package expr

import (
	"fmt"
	"sort"

	"github.com/superdb/super"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/runtime/sam/expr"
	"github.com/superdb/super/vector"
)

// Renamer renames one or more fields in a record.  See [expr.Renamer], on which
// it relies, for more detail.  The keys of a map with string keys are renamed
// like fields.
type Renamer struct {
	sctx    *super.Context
	defuse  *SuperDefuse
	renamer *expr.Renamer
	// srcs and dsts are the paths of a rename with static paths, which is
	// needed to rename the keys of maps.
	srcs, dsts field.List
}

func NewRenamer(sctx *super.Context, srcs, dsts []*expr.Lval) *Renamer {
	r := &Renamer{sctx: sctx, defuse: NewSuperDefuse(sctx), renamer: expr.NewRenamer(sctx, srcs, dsts)}
	for k := range srcs {
		src, ok1 := srcs[k].Path()
		dst, ok2 := dsts[k].Path()
		if !ok1 || !ok2 || expr.CheckRenameField(src, dst) != nil {
			r.srcs, r.dsts = nil, nil
			break
		}
		r.srcs = append(r.srcs, src)
		r.dsts = append(r.dsts, dst)
	}
	return r
}

func (r *Renamer) Eval(vec vector.Any) vector.Any {
	return vector.Apply(vector.ApplyNone, r.eval, r.defuse.Eval(vec))
}

func (r *Renamer) eval(vecs ...vector.Any) vector.Any {
	vec := vecs[0]
	if r.srcs != nil && r.hasMap(vec.Type()) {
		return r.renameWithMaps(vec)
	}
	recVec, ok := vector.PushViewOrConst(vector.Under(vec)).(*vector.Record)
	if !ok {
		return vec
	}
	val, err := r.renamer.EvalToValAndError(super.NewValue(vec.Type(), nil))
	if err != nil {
		return vector.NewWrappedError(r.sctx, err.Error(), vec)
	}
	return recVec.ChangeType(val.Type().(*super.TypeRecord))
}

// hasMap reports whether a map with string keys is a value of type typ or is
// on the path of a rename.
func (r *Renamer) hasMap(typ super.Type) bool {
	for _, src := range r.srcs {
		if mapOnPath(typ, src) {
			return true
		}
	}
	return false
}

func mapOnPath(typ super.Type, path field.Path) bool {
	switch typ := super.TypeUnder(typ).(type) {
	case *super.TypeMap:
		return super.TypeUnder(typ.KeyType) == super.TypeString
	case *super.TypeRecord:
		if len(path) > 1 {
			if f, ok := typ.TypeOfField(path[0]); ok {
				return mapOnPath(f, path[1:])
			}
		}
	}
	return false
}

// renameWithMaps renames the fields or keys of vec one rename at a time.
// A value for which a rename would duplicate a key is an error.
func (r *Renamer) renameWithMaps(vec vector.Any) vector.Any {
	out := vec
	for k, src := range r.srcs {
		var bad []uint32
		if out, bad = r.renamePath(out, src, r.dsts[k][len(src)-1]); len(bad) > 0 {
			msg := fmt.Sprintf("rename: duplicate field: %q", r.dsts[k][len(src)-1])
			errs := vector.NewWrappedError(r.sctx, msg, vector.Pick(vec, bad))
			if len(bad) == int(vec.Len()) {
				return errs
			}
			good := complement(bad, vec.Len())
			return vector.Combine(r.renameWithMaps(vector.Pick(vec, good)), bad, errs)
		}
	}
	return out
}

// complement returns the slots of a vector of length n that aren't in slots,
// which are in order.
func complement(slots []uint32, n uint32) []uint32 {
	out := make([]uint32, 0, int(n)-len(slots))
	var k int
	for slot := range n {
		if k < len(slots) && slots[k] == slot {
			k++
			continue
		}
		out = append(out, slot)
	}
	return out
}

// renamePath renames the field or key at path in vec to dst.  If that would
// duplicate a field or key, it returns the slots of the values in vec for
// which it would.
func (r *Renamer) renamePath(vec vector.Any, path field.Path, dst string) (vector.Any, []uint32) {
	if m, ok := stringKeyedMap(vec); ok {
		return r.renameMap(m, path, dst)
	}
	rec, ok := vector.PushViewOrConst(vector.Under(vec)).(*vector.Record)
	if !ok {
		return vec, nil
	}
	i, ok := rec.Typ.IndexOfField(path[0])
	if !ok {
		return vec, nil
	}
	fields := append([]super.Field(nil), rec.Typ.Fields...)
	vecs := append([]vector.Any(nil), rec.Fields...)
	if len(path) == 1 {
		fields[i] = super.NewField(dst, fields[i].Type)
	} else {
		inner, bad := r.renamePath(vecs[i], path[1:], dst)
		if len(bad) > 0 {
			return nil, bad
		}
		vecs[i] = inner
		fields[i] = super.NewField(fields[i].Name, inner.Type())
	}
	typ, err := r.sctx.LookupTypeRecord(fields)
	if err != nil {
		// The new field name duplicates another field in every value.
		return nil, complement(nil, vec.Len())
	}
	return vector.NewRecord(typ, vecs, rec.Len()), nil
}

// renameMap renames key path[0] of the maps of m to dst or, for a longer
// path, renames the rest of the path in the values of that key.
func (r *Renamer) renameMap(m *vector.Map, path field.Path, dst string) (vector.Any, []uint32) {
	keys := mapKeys(m)
	if len(path) == 1 {
		var bad []uint32
		for i := range m.Len() {
			var hasSrc, hasDst bool
			for off := m.Offsets[i]; off < m.Offsets[i+1]; off++ {
				hasSrc = hasSrc || keys[off] == path[0]
				hasDst = hasDst || keys[off] == dst
			}
			if hasSrc && hasDst && dst != path[0] {
				bad = append(bad, i)
			}
		}
		if len(bad) > 0 {
			return nil, bad
		}
		keyVec := vector.NewStringEmpty(0)
		for _, key := range keys {
			if key == path[0] {
				key = dst
			}
			keyVec.Append(key)
		}
		return newMapLike(r.sctx, m, m.Offsets, keyVec, m.Values), nil
	}
	var offs []uint32
	for off, key := range keys {
		if key == path[0] {
			offs = append(offs, uint32(off))
		}
	}
	if len(offs) == 0 {
		return m, nil
	}
	// Rename in each type of the values (e.g., each record type of a union)
	// separately.
	vals := newEntries(vector.Pick(m.Values, offs))
	srcs := []vector.Any{m.Values}
	partSrc := make([]uint32, len(vals.vecs))
	badParts := make([]map[uint32]bool, len(vals.vecs))
	for tag, part := range vals.vecs {
		if part == nil {
			continue
		}
		out, bad := r.renamePath(part, path[1:], dst)
		if len(bad) > 0 {
			badParts[tag] = map[uint32]bool{}
			for _, slot := range bad {
				badParts[tag][slot] = true
			}
			continue
		}
		partSrc[tag] = uint32(len(srcs))
		srcs = append(srcs, out)
	}
	var rows []uint32
	tags := make([]uint32, len(keys))
	idxs := make([]uint32, len(keys))
	for off := range keys {
		idxs[off] = uint32(off)
	}
	for k, off := range offs {
		tag, idx := vals.at(uint32(k))
		if badParts[tag] != nil {
			if badParts[tag][idx] {
				// Report the map holding the bad value.
				if row := rowOf(m.Offsets, off); len(rows) == 0 || rows[len(rows)-1] != row {
					rows = append(rows, row)
				}
			}
			continue
		}
		tags[off], idxs[off] = partSrc[tag], idx
	}
	if len(rows) > 0 {
		return nil, rows
	}
	return rebuildMap(r.sctx, m, m.Offsets, keys, srcs, tags, idxs), nil
}

// rowOf returns the index of the map whose entries include off.
func rowOf(offsets []uint32, off uint32) uint32 {
	return uint32(sort.Search(len(offsets)-1, func(i int) bool { return offsets[i+1] > off }))
}
