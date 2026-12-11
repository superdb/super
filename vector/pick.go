package vector

import (
	"github.com/superdb/super"
	"github.com/superdb/super/vector/bitvec"
)

// Pick takes any vector vec and an index and returns a new vector consisting of the
// elements in the index.  The new vector may keep index, so the caller must not
// change it.
func Pick(val Any, index []uint32) Any {
	switch val := val.(type) {
	case *Bool:
		return NewBool(val.Bits.Pick(index))
	case *Const:
		return NewConst(val.Any, uint32(len(index)))
	case *Dict:
		index2 := make([]byte, len(index))
		counts := make([]uint32, val.Any.Len())
		for k, idx := range index {
			v := val.Index[idx]
			index2[k] = v
			counts[v]++
		}
		return NewDict(val.Any, index2, counts)
	case *Error:
		return NewError(val.Typ, Pick(val.Vals, index))
	case *Missing:
		return NewMissing(uint32(len(index)))
	case *TypeOnly:
		return NewTypeOnly(val.typ, uint32(len(index)))
	case *None:
		return NewNone(uint32(len(index)))
	case *NoRip:
		return &NoRip{Pick(val.Any, index)}
	case *Null:
		return NewNull(uint32(len(index)))
	case *Union:
		tags, values := viewForUnionOrDynamic(index, val.Tags(), val.ForwardTagMap(), val.Values())
		return NewUnion(val.Typ, tags, values)
	case *Dynamic:
		return pickDynamic(val, index)
	case *View:
		index2 := make([]uint32, len(index))
		for k, idx := range index {
			index2[k] = uint32(val.Index[idx])
		}
		return NewView(val.Any, index2)
	case *Named:
		// Wrapped View under Named so vector.Under still works.
		return &Named{val.Typ, Pick(val.Any, index)}
	case *Ref:
		return &Ref{val.Typ, Pick(val.Any, index)}
	case *Option:
		switch vec := val.Any.(type) {
		case *None:
			return NewOptionNone(val.Typ, uint32(len(index)))
		case *Dynamic:
			tags, someIndex := optionTags(vec, index)
			noneLen := uint32(len(tags) - len(someIndex))
			some := Pick(vec.Values[super.OptionSomeTag], someIndex)
			return NewOption(val.Typ, tags, some, NewNone(noneLen))
		default:
			return NewOptionSome(val.Typ, Pick(val.Any, index))
		}
	case nil:
		return nil
	}
	return &View{val, index}
}

func viewForUnionOrDynamic(index, tags, forward []uint32, values []Any) ([]uint32, []Any) {
	counts := make([]uint32, len(values))
	resultTags := make([]uint32, len(index))
	for k, index := range index {
		tag := tags[index]
		counts[tag]++
		resultTags[k] = tag
	}
	space := make([]uint32, len(index))
	indexes := make([][]uint32, len(values))
	var off uint32
	for k, n := range counts {
		indexes[k] = space[off : off : off+n]
		off += n
	}
	for k, index := range index {
		tag := resultTags[k]
		indexes[tag] = append(indexes[tag], forward[index])
	}
	results := make([]Any, len(values))
	for k := range results {
		results[k] = Pick(values[k], indexes[k])
	}
	return resultTags, results
}

// pickDynamic is like viewForUnionOrDynamic but omits the values with no
// elements in index and renumbers the tags of the rest.  Unlike a union, a
// dynamic needn't keep a vector for each of its types, and picking the empty
// ones would recurse through every type of any nested unions and dynamics.
func pickDynamic(d *Dynamic, index []uint32) *Dynamic {
	tags, forward := d.Tags, d.ForwardTagMap()
	counts := make([]uint32, len(d.Values))
	for _, slot := range index {
		counts[tags[slot]]++
	}
	newTag := make([]uint32, len(d.Values))
	var n uint32
	for tag, count := range counts {
		if count > 0 {
			newTag[tag] = n
			n++
		}
	}
	space := make([]uint32, len(index))
	indexes := make([][]uint32, n)
	var off uint32
	for tag, count := range counts {
		if count > 0 {
			indexes[newTag[tag]] = space[off : off : off+count]
			off += count
		}
	}
	resultTags := make([]uint32, len(index))
	for k, slot := range index {
		tag := newTag[tags[slot]]
		resultTags[k] = tag
		indexes[tag] = append(indexes[tag], forward[slot])
	}
	values := make([]Any, 0, n)
	for tag, count := range counts {
		if count > 0 {
			values = append(values, Pick(d.Values[tag], indexes[newTag[tag]]))
		}
	}
	return NewDynamic(resultTags, values)
}

func optionTags(d *Dynamic, index []uint32) ([]uint32, []uint32) {
	tags := d.Tags
	forward := d.ForwardTagMap()
	newTags := make([]uint32, 0, len(index))
	var someIndex []uint32
	for _, slot := range index {
		newTag := tags[slot]
		newTags = append(newTags, newTag)
		if newTag == super.OptionSomeTag {
			someIndex = append(someIndex, forward[slot])
		}
	}
	return newTags, someIndex
}

// ReversePick is like Pick but it builds the vector from the elements
// that are not in the index maintaining the element order of vec.
func ReversePick(vec Any, index []uint32) Any {
	return Pick(vec, bitvec.ReverseIndex(index, vec.Len()))
}
