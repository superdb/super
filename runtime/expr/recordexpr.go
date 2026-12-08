package expr

import (
	"slices"

	"github.com/superdb/super"
	"github.com/superdb/super/vector"
)

type RecordElem interface {
	recordElemSum()
}

type FieldElem struct {
	Name string
	Expr Evaluator
}

type SpreadElem struct {
	Expr Evaluator
}

func (*FieldElem) recordElemSum()  {}
func (*SpreadElem) recordElemSum() {}

func NewRecordExpr(sctx *super.Context, elems []RecordElem) Evaluator {
	return &recordExpr{
		sctx:         sctx,
		elems:        elems,
		fieldIndexes: map[string]int{},
		defuse:       NewSuperDefuse(sctx),
	}
}

// NewPutRecordExpr returns a record expression for the put operator, whose
// first element spreads the value being put into.  When that value is a map
// with string keys, the result is the map with the fields' keys set rather
// than a record.
func NewPutRecordExpr(sctx *super.Context, elems []RecordElem) Evaluator {
	r := NewRecordExpr(sctx, elems).(*recordExpr)
	r.put = true
	return r
}

type recordExpr struct {
	sctx  *super.Context
	elems []RecordElem

	elemVecs     []vector.Any
	fields       []super.Field
	fieldIndexes map[string]int
	fieldVecs    []vector.Any
	// defuse is for defusing spread values.
	defuse *SuperDefuse
	// put is true for the put operator (see NewPutRecordExpr).
	put bool
}

func (r *recordExpr) Eval(this vector.Any) vector.Any {
	if len(r.elems) == 0 {
		typ := r.sctx.MustLookupTypeRecord(nil)
		return vector.NewRecord(typ, nil, this.Len())
	}
	r.elemVecs = r.elemVecs[:0]
	for k, elem := range r.elems {
		var vec vector.Any
		switch elem := elem.(type) {
		case *FieldElem:
			vec = elem.Expr.Eval(this)
		case *SpreadElem:
			vec = r.defuse.Eval(elem.Expr.Eval(this))
			if !r.put || k != 0 {
				// A map with string keys spreads its keys as fields.
				vec = vector.Apply(vector.ApplyNone, r.mapToRecords, vec)
			}
		default:
			panic(elem)
		}
		r.elemVecs = append(r.elemVecs, vec)
	}
	return vector.Apply(vector.ApplyNone, r.eval, r.elemVecs...)
}

func (r *recordExpr) mapToRecords(vecs ...vector.Any) vector.Any {
	vec := vecs[0]
	if m, ok := stringKeyedMap(vec); ok {
		return mapToRecords(r.sctx, m)
	}
	if union, ok := vector.Under(vec).(*vector.Union); ok && hasStringKeyedMap(union.Typ) {
		// Spread a map under a union (as eval does for a record).
		return vector.Apply(vector.ApplyNone, r.mapToRecords, union.Dynamic())
	}
	return vec
}

func hasStringKeyedMap(typ *super.TypeUnion) bool {
	return slices.ContainsFunc(typ.Types, func(t super.Type) bool {
		m, ok := super.TypeUnder(t).(*super.TypeMap)
		return ok && super.TypeUnder(m.KeyType) == super.TypeString
	})
}

func (r *recordExpr) eval(vecs ...vector.Any) vector.Any {
	if r.put {
		if m, ok := stringKeyedMap(vecs[0]); ok {
			return r.putMap(m, vecs[1:])
		}
	}
	for k, vec := range vecs {
		if _, ok := r.elems[k].(*SpreadElem); !ok {
			continue
		}
		if union, ok := vector.Under(vec).(*vector.Union); ok {
			// As with field access, spread the value under a union so
			// that each record in the union contributes its fields.
			vecs = slices.Clone(vecs)
			vecs[k] = union.Dynamic()
			return vector.Apply(vector.ApplyNone, r.eval, vecs...)
		}
	}
	r.fields = r.fields[:0]
	clear(r.fieldIndexes)
	r.fieldVecs = make([]vector.Any, 0, len(r.elems))
	for k, vec := range vecs {
		// We catch just the errors, nulls, and missings and we don't wrap the errors
		// because they appear in the record expression so context is obvious.
		if v, ok := Catch(r.sctx, CatchError|CatchNull, vec, ""); ok {
			vec = v
		}
		switch elem := r.elems[k].(type) {
		case *FieldElem:
			// Only pure nones disappear in record expressions.
			// Named nones survive in their named type.
			if vec.Type() == super.TypeNone {
				r.deleteField(elem.Name)
				continue
			}
			r.addOrUpdateField(elem.Name, vec)
		case *SpreadElem:
			r.spread(vec)
		default:
			panic(elem)
		}
	}
	typ := r.sctx.MustLookupTypeRecord(r.fields)
	return vector.NewRecord(typ, r.fieldVecs, vecs[0].Len())
}

func (r *recordExpr) addOrUpdateField(name string, vec vector.Any) {
	if i, ok := r.fieldIndexes[name]; ok {
		r.fields[i].Type = vec.Type()
		r.fieldVecs[i] = vec
		return
	}
	r.fieldIndexes[name] = len(r.fields)
	r.fields = append(r.fields, super.NewField(name, vec.Type()))
	r.fieldVecs = append(r.fieldVecs, vec)
}

func (r *recordExpr) deleteField(name string) {
	i, ok := r.fieldIndexes[name]
	if !ok {
		return
	}
	r.fields = slices.Delete(r.fields, i, i+1)
	r.fieldVecs = slices.Delete(r.fieldVecs, i, i+1)
	delete(r.fieldIndexes, name)
	for name, j := range r.fieldIndexes {
		if j > i {
			r.fieldIndexes[name] = j - 1
		}
	}
}

func (r *recordExpr) spread(vec vector.Any) {
	// A value that isn't a record contributes no fields.
	switch vec := vector.Under(vec).(type) {
	case *vector.Record:
		for k, f := range super.TypeRecordOf(vec.Type()).Fields {
			r.addOrUpdateField(f.Name, vec.Fields[k])
		}
	case *vector.View:
		if rec, ok := vec.Any.(*vector.Record); ok {
			for k, f := range super.TypeRecordOf(rec.Type()).Fields {
				r.addOrUpdateField(f.Name, vector.Pick(rec.Fields[k], vec.Index))
			}
		}
	case *vector.Const:
		if rec, ok := vector.PushViewOrConst(vec).(*vector.Record); ok {
			for k, f := range super.TypeRecordOf(rec.Type()).Fields {
				r.addOrUpdateField(f.Name, rec.Fields[k])
			}
		}
	}
}

// putMap returns the maps of m with keys set by the elements of r after the
// first, whose values are in vecs: a field sets its key, and a spread sets the
// keys of its record's fields (e.g., for put a:={...b} into a map a, which
// merges b's fields into a as it would for a record a).
func (r *recordExpr) putMap(m *vector.Map, vecs []vector.Any) vector.Any {
	return r.putMapFrom(1, m, vecs)
}

// putMapFrom is putMap for the elements of r starting at r.elems[start].
func (r *recordExpr) putMapFrom(start int, m *vector.Map, vecs []vector.Any) vector.Any {
	var names []string
	var values []vector.Any
	index := map[string]int{}
	set := func(name string, vec vector.Any) {
		if i, ok := index[name]; ok {
			values[i] = vec
			return
		}
		index[name] = len(names)
		names = append(names, name)
		values = append(values, vec)
	}
	for k, vec := range vecs {
		switch elem := r.elems[start+k].(type) {
		case *FieldElem:
			if v, ok := Catch(r.sctx, CatchError|CatchNull, vec, ""); ok {
				vec = v
			}
			set(elem.Name, vec)
		case *SpreadElem:
			under := vector.Under(vec)
			if union, ok := under.(*vector.Union); ok {
				under = union.Dynamic()
			}
			if d, ok := under.(*vector.Dynamic); ok {
				// The spread's fields vary by row, so put the keys so far
				// and then put the rest for each of the spread's types.
				out := putMap(r.sctx, m, names, values)
				rest := append([]vector.Any{out, d}, vecs[k+1:]...)
				next := start + k
				return vector.Apply(vector.ApplyNone, func(vecs ...vector.Any) vector.Any {
					m, ok := stringKeyedMap(vecs[0])
					if !ok {
						return vecs[0]
					}
					return r.putMapFrom(next, m, vecs[1:])
				}, rest...)
			}
			if rec, ok := vector.PushViewOrConst(under).(*vector.Record); ok {
				for j, f := range super.TypeRecordOf(rec.Type()).Fields {
					set(f.Name, rec.Fields[j])
				}
			}
			// As for a record, a spread value that isn't a record adds
			// no fields.
		default:
			panic(elem)
		}
	}
	return putMap(r.sctx, m, names, values)
}
