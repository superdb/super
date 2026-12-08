package op

import (
	"github.com/superdb/super"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vio"
)

// Unnest is the unnest operator.  If field isn't empty, the unnested value is
// a record whose field named field is unnested and whose other fields are
// copied to each unnested value.  Otherwise, the unnested value must be an
// array or set.
type Unnest struct {
	sctx   *super.Context
	defuse *expr.SuperDefuse
	parent vio.Puller
	expr   expr.Evaluator
	field  string
}

func NewUnnest(sctx *super.Context, parent vio.Puller, e expr.Evaluator, field string) *Unnest {
	return &Unnest{
		sctx:   sctx,
		defuse: expr.NewSuperDefuse(sctx),
		parent: parent,
		expr:   e,
		field:  field,
	}
}

func (u *Unnest) Pull(done bool) (vector.Any, error) {
	for {
		vec, err := u.parent.Pull(done)
		if vec == nil || err != nil {
			return nil, err
		}
		// Deeply deunion but don't defuse: a super value is defused only
		// as needed by flatten so the elements of a fused array stay
		// fused.
		vec = ripUnions(u.expr.Eval(vec))
		// An unnested value may be a plain none (e.g., an element of an
		// array of type [int64|none]), which is dropped as for the values
		// operator.
		vec, _ = u.flatten(vec, u.field != "")
		if vec = dropPlainNones(vec); vec != nil {
			return vec, nil
		}
	}
}

// flatten unnests vec, which is a record whose field named u.field is
// unnested if record is true and otherwise an array or set, and returns the
// unnested values and the offsets of the values of each slot of vec.  It
// returns nil values for nulls and plain nones, which produce no values, and
// nil offsets for errors, which map one-to-one to the slots of vec.
func (u *Unnest) flatten(vec vector.Any, record bool) (vector.Any, []uint32) {
	if dynamic, ok := vec.(*vector.Dynamic); ok {
		return u.flattenDynamic(dynamic, record)
	}
	if vec.Len() == 0 || isNoneVec(vec) {
		// An empty vector (e.g., a member of a union with no values)
		// has nothing to unnest.
		return nil, nil
	}
	if vec.Kind() == vector.KindSuper {
		return u.flattenSuper(vec, record)
	}
	vec = vector.Under(vec)
	if c, ok := vec.(*vector.Const); ok {
		// Expand a constant (e.g., under(<int64|string>)) so it can be
		// unnested like any other vector.
		vec = vector.Under(vector.Pick(c.Any, make([]uint32, c.Len())))
	}
	switch vec.Kind() {
	case vector.KindNull:
		return nil, nil
	case vector.KindRecord:
		if record {
			return u.flattenRecord(vector.PushViewOrConst(vec).(*vector.Record))
		}
	case vector.KindArray:
		array := vector.PushViewOrConst(vec).(*vector.Array)
		return vector.Deunion(array.Values), array.Offsets
	case vector.KindSet:
		set := vector.PushViewOrConst(vec).(*vector.Set)
		return vector.Deunion(set.Values), set.Offsets
	}
	return vector.NewWrappedError(u.sctx, "unnest: encountered non-array value", vec), nil
}

// flattenSuper unnests a super value.  The elements of a fused array or set
// are themselves self-describing (i.e., each is a value of the element's
// fused type that is either a super value or of a type that needs no
// subtype to defuse), so the unnested elements are simply the fused
// elements, which are defused later only if and when needed.  Any other
// super value (e.g., a fused record, whose subtypes may lack some of its
// fields, or super(all)) is defused.
func (u *Unnest) flattenSuper(vec vector.Any, record bool) (vector.Any, []uint32) {
	vec = vector.PushViewOrConst(vec)
	if sup, ok := vec.(*vector.Super); ok && !record && isFusedList(sup.Typ.Type) {
		return u.flatten(ripUnions(sup.Values), false)
	}
	return u.flatten(ripUnions(u.defuse.Eval(vec)), record)
}

// isFusedList returns true if typ, the fused type of a super value, is an
// array or set type or a union of only array, set, null, and missing types.  Any other
// value is defused before unnesting so, e.g., the error for a non-array value
// has its defused value.
func isFusedList(typ super.Type) bool {
	switch typ := super.TypeUnder(typ).(type) {
	case *super.TypeArray, *super.TypeSet:
		return true
	case *super.TypeUnion:
		for _, t := range typ.Types {
			switch super.TypeUnder(t).(type) {
			case *super.TypeArray, *super.TypeSet:
			default:
				if t != super.TypeNull && t != super.TypeMissing {
					return false
				}
			}
		}
		return true
	}
	return false
}

func ripUnions(vec vector.Any) vector.Any {
	return vector.Apply(vector.ApplyRipUnions, func(vecs ...vector.Any) vector.Any {
		return vecs[0]
	}, vec)
}

func (u *Unnest) flattenDynamic(vec *vector.Dynamic, record bool) (vector.Any, []uint32) {
	vecs := make([]vector.Any, len(vec.Values))
	vecOffsets := make([][]uint32, len(vec.Values))
	for i, vec := range vec.Values {
		if vec == nil {
			continue
		}
		vecs[i], vecOffsets[i] = u.flatten(vec, record)
	}
	// rebuild tag map
	counts := make([]uint32, len(vec.Values))
	offsets := []uint32{0}
	var length uint32
	var tags []uint32
	for _, tag := range vec.Tags {
		if vecs[tag] == nil {
			// A null or plain none produces no values.
			offsets = append(offsets, length)
			continue
		}
		if offsets := vecOffsets[tag]; offsets != nil {
			start := counts[tag]
			for range offsets[start+1] - offsets[start] {
				tags = append(tags, tag)
				length++
			}
			counts[tag]++
		} else {
			tags = append(tags, tag)
			length++
		}
		offsets = append(offsets, length)
	}
	if length == 0 {
		// Every slot is a null or plain none, which produce no values.
		return nil, nil
	}
	return vector.Stitch(vector.NewDynamic(tags, vecs)), offsets
}

// flattenRecord unnests the field named u.field of each record in vec and
// copies the record's other fields to each unnested value.
func (u *Unnest) flattenRecord(vec *vector.Record) (vector.Any, []uint32) {
	k, ok := vec.Typ.IndexOfField(u.field)
	if !ok {
		// The field is absent since its value is a plain none, which
		// disappears from a record, so as for an unnamed unnest, there's
		// nothing to unnest.
		return nil, nil
	}
	if union, ok := vec.Fields[k].(*vector.Union); ok {
		dynamic := union.Dynamic()
		rtags := dynamic.ReverseTagMap()
		vals := make([]vector.Any, 0, len(dynamic.Values))
		for i, val := range dynamic.Values {
			fields := make([]vector.Any, len(vec.Fields))
			for j, f := range vec.Fields {
				if j == k {
					fields[j] = val
				} else {
					fields[j] = vector.Pick(f, rtags[i])
				}
			}
			vals = append(vals, u.newRecord(vec.Typ, fields))
		}
		return u.flattenDynamic(vector.NewDynamic(dynamic.Tags, vals), true)
	}
	vals, offsets := u.flatten(vec.Fields[k], false)
	if offsets == nil {
		// vals is nil for nulls or errors for non-array values.
		return vals, nil
	}
	index := make([]uint32, 0, vals.Len())
	for slot := range vec.Len() {
		for range offsets[slot+1] - offsets[slot] {
			index = append(index, slot)
		}
	}
	fields := make([]vector.Any, len(vec.Fields))
	for j, f := range vec.Fields {
		if j == k {
			fields[j] = vals
		} else {
			fields[j] = vector.Pick(f, index)
		}
	}
	return vector.Apply(vector.ApplyNone, func(vecs ...vector.Any) vector.Any {
		return u.newRecord(vec.Typ, vecs)
	}, fields...), offsets
}

// newRecord returns a record vector of the fields of typ whose values are
// vecs, where the type of each field is the type of its value.  All vecs
// have the same length.
// A field whose value is a plain none disappears, as in a record expression.
func (u *Unnest) newRecord(typ *super.TypeRecord, vecs []vector.Any) vector.Any {
	n := vecs[0].Len()
	fields := make([]super.Field, 0, len(vecs))
	out := make([]vector.Any, 0, len(vecs))
	for j, vec := range vecs {
		if isNoneVec(vec) {
			continue
		}
		fields = append(fields, super.NewField(typ.Fields[j].Name, vec.Type()))
		out = append(out, vec)
	}
	return vector.NewRecord(u.sctx.MustLookupTypeRecord(fields), out, n)
}

// Map implements SubqueryStage.
func (u *Unnest) Map(vec vector.Any) (vector.Any, []uint32) {
	out, offsets := u.flatten(ripUnions(u.expr.Eval(vec)), u.field != "")
	if out == nil {
		return nil, nil
	}
	var index []uint32
	if offsets != nil {
		// The values of slot k of vec are at offsets[k] up to
		// offsets[k+1] in out.  Otherwise (e.g., for errors), out maps
		// one-to-one to vec.
		index = make([]uint32, 0, out.Len())
		for slot := range uint32(len(offsets) - 1) {
			for range offsets[slot+1] - offsets[slot] {
				index = append(index, slot)
			}
		}
		if len(index) != int(out.Len()) {
			panic("unnest: offsets do not match unnested values")
		}
	}
	out, kept := dropPlainNonesIndex(out)
	if out == nil {
		return nil, nil
	}
	return out, composeIndex(index, kept)
}
