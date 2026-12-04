package vector

import (
	"github.com/superdb/super/scode"
)

type View struct {
	Any
	Index []uint32
}

var _ Any = (*View)(nil)

func NewView(vec Any, index []uint32) *View {
	return &View{vec, index}
}

func (v *View) Len() uint32 {
	return uint32(len(v.Index))
}

func (v *View) Serialize(b *scode.Builder, slot uint32) {
	v.Any.Serialize(b, v.Index[slot])
}

func UnwrapView(vec Any) (Any, []uint32) {
	if view, ok := vec.(*View); ok {
		return view.Any, view.Index
	}
	return vec, nil
}

// UnwrapViewOrConst is like UnwrapView but also unwraps a Const into its
// underlying value and an index that refers to that value for every slot.
func UnwrapViewOrConst(vec Any) (Any, []uint32) {
	if c, ok := vec.(*Const); ok {
		return c.Any, make([]uint32, c.Len())
	}
	return UnwrapView(vec)
}

func PushViewOrConst(val Any) Any {
	if c, ok := val.(*Const); ok {
		switch c.Kind() {
		case KindArray, KindSet, KindMap, KindRecord, KindSuper:
			// Expand a container (or super) Const into a view of its
			// value repeated for every slot.
			val = Pick(c.Any, make([]uint32, c.Len()))
		default:
			return val
		}
	}
	view, ok := val.(*View)
	if !ok {
		return val
	}
	if view.Len() == 0 {
		return NewEmpty(view.Type())
	}
	switch val := view.Any.(type) {
	case *Record:
		var fields []Any
		for _, field := range val.Fields {
			fields = append(fields, Pick(field, view.Index))
		}
		return NewRecord(val.Typ, fields, view.Len())
	case *Array:
		inner, offsets := pickList(val.Values, view.Index, val.Offsets)
		return NewArray(val.Typ, offsets, inner)
	case *Set:
		inner, offsets := pickList(val.Values, view.Index, val.Offsets)
		return NewSet(val.Typ, offsets, inner)
	case *Map:
		keys, offsets := pickList(val.Keys, view.Index, val.Offsets)
		values, _ := pickList(val.Values, view.Index, val.Offsets)
		return NewMap(val.Typ, offsets, keys, values)
	case *Super:
		// The picked subtypes are mapped into the query context only if
		// they're used.
		subtypes := val.Subtypes.Pick(view.Index)
		return &Super{Typ: val.Typ, Values: Pick(val.Values, view.Index), Subtypes: subtypes}
	case *Option:
		return Pick(val, view.Index)
	case *TypeValue:
		return val.Pick(view.Index)
	default:
		return view
	}
}

func pickList(inner Any, index, offsets []uint32) (Any, []uint32) {
	newOffsets := []uint32{0}
	var innerIndex []uint32
	for _, idx := range index {
		start, end := offsets[idx], offsets[idx+1]
		for ; start < end; start++ {
			innerIndex = append(innerIndex, start)
		}
		newOffsets = append(newOffsets, uint32(len(innerIndex)))
	}
	return Pick(inner, innerIndex), newOffsets
}
