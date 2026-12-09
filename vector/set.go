package vector

import (
	"bytes"
	"encoding/binary"
	"slices"

	"github.com/superdb/super"
	"github.com/superdb/super/scode"
)

type Set struct {
	Typ     *super.TypeSet
	Offsets []uint32
	Values  Any
}

var _ Any = (*TypeValue)(nil)

func NewSet(typ *super.TypeSet, offsets []uint32, values Any) *Set {
	return &Set{typ, offsets, values}
}

func (*Set) Kind() Kind {
	return KindSet
}

func (s *Set) Type() super.Type {
	return s.Typ
}

func (s *Set) Len() uint32 {
	return uint32(len(s.Offsets) - 1)
}

func (s *Set) Serialize(b *scode.Builder, slot uint32) {
	off := s.Offsets[slot]
	b.BeginContainer()
	for end := s.Offsets[slot+1]; off < end; off++ {
		s.Values.Serialize(b, off)
	}
	b.TransformContainer(super.NormalizeSet)
	b.EndContainer()
}

// NormalizeSet returns a set vector of type typ whose sets hold the values
// of vals delimited by offsets, with each set's elements sorted and
// de-duplicated as super.NormalizeSet does for a set body.  The result
// may share offsets and vals.
func NormalizeSet(typ *super.TypeSet, offsets []uint32, vals Any) *Set {
	var b scode.Builder
	var buf []byte
	var elems []setElem
	// cmp orders elements as bytes.Compare orders their tag-and-body
	// encodings.  Comparing the keys first avoids most calls to
	// bytes.Compare.
	cmp := func(x, y setElem) int {
		if x.key != y.key {
			if x.key < y.key {
				return -1
			}
			return 1
		}
		return bytes.Compare(buf[x.start:x.end], buf[y.start:y.end])
	}
	var changed bool
	newOffsets := make([]uint32, 1, len(offsets))
	index := make([]uint32, 0, vals.Len())
	for i := range len(offsets) - 1 {
		lo, hi := offsets[i], offsets[i+1]
		if hi-lo < 2 {
			for slot := lo; slot < hi; slot++ {
				index = append(index, slot)
			}
			newOffsets = append(newOffsets, uint32(len(index)))
			continue
		}
		b.Truncate()
		elems = elems[:0]
		for slot := lo; slot < hi; slot++ {
			start := uint32(len(b.Bytes()))
			vals.Serialize(&b, slot)
			elems = append(elems, setElem{slot: slot, start: start, end: uint32(len(b.Bytes()))})
		}
		buf = b.Bytes()
		for k := range elems {
			elems[k].key = setElemKey(buf[elems[k].start:elems[k].end])
		}
		sorted := true
		for k := 1; k < len(elems); k++ {
			if cmp(elems[k-1], elems[k]) >= 0 {
				sorted = false
				break
			}
		}
		if sorted {
			for _, e := range elems {
				index = append(index, e.slot)
			}
		} else {
			changed = true
			slices.SortFunc(elems, cmp)
			index = append(index, elems[0].slot)
			for k := 1; k < len(elems); k++ {
				if cmp(elems[k-1], elems[k]) != 0 {
					index = append(index, elems[k].slot)
				}
			}
		}
		newOffsets = append(newOffsets, uint32(len(index)))
	}
	if !changed {
		return NewSet(typ, offsets, vals)
	}
	return NewSet(typ, newOffsets, Pick(vals, index))
}

type setElem struct {
	key        uint64
	slot       uint32
	start, end uint32
}

// setElemKey returns the first eight bytes of elem as a big-endian integer,
// padding with zeros if elem is shorter, so that keys order as the bytes
// do and only equal keys need a full comparison.
func setElemKey(elem []byte) uint64 {
	if len(elem) >= 8 {
		return binary.BigEndian.Uint64(elem)
	}
	var key uint64
	for _, c := range elem {
		key = key<<8 | uint64(c)
	}
	return key << (8 * (8 - len(elem)))
}
