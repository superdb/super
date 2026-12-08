package jsonvec

import (
	"fmt"
	"strings"

	"github.com/superdb/super/vector"
)

var _ Value = (*Map)(nil)

// Map is a JSON object whose keys are treated as the keys of a map with
// string keys rather than the fields of a record, e.g., an object whose keys
// are IDs.  Its values are built, like an array's elements, as a single
// value so values of different types are fused.
type Map struct {
	Offsets []uint32
	Keys    *vector.String
	// elem is the value of every key.
	elem *Element
	// seen holds the keys of the current object to detect duplicates.
	seen map[string]struct{}
}

func NewMap() *Map {
	return &Map{
		Offsets: []uint32{0},
		Keys:    vector.NewStringEmpty(0),
		elem:    &Element{Value: Unknown{}},
		seen:    make(map[string]struct{}),
	}
}

func (m *Map) BeginMap() Value {
	clear(m.seen)
	return m
}

func (m *Map) Field(name string) Value {
	if _, ok := m.seen[name]; ok {
		return &Element{err: fmt.Errorf("duplicate field %q", name)}
	}
	// name is from an unsafe string conversion so it needs to be cloned
	// here.
	m.seen[strings.Clone(name)] = struct{}{}
	m.Keys.Append(name)
	return m.elem
}

func (m *Map) EndRecord() {
	m.Offsets = append(m.Offsets, m.Keys.Len())
}

// Inner returns the value of the map's keys or nil if there are none.
func (m *Map) Inner() Value {
	if _, ok := m.elem.Value.(Unknown); ok {
		return nil
	}
	return m.elem.Value
}

func (m *Map) OnNone() Value           { return ToUnion(m).OnNone() }
func (m *Map) OnNull() Value           { return ToUnion(m).OnNull() }
func (m *Map) OnBool(v bool) Value     { return ToUnion(m).OnBool(v) }
func (m *Map) OnInt(v int64) Value     { return ToUnion(m).OnInt(v) }
func (m *Map) OnFloat(v float64) Value { return ToUnion(m).OnFloat(v) }
func (m *Map) OnString(v string) Value { return ToUnion(m).OnString(v) }
func (m *Map) BeginRecord() Value      { return ToUnion(m).BeginRecord() }
func (m *Map) BeginArray() Value       { return ToUnion(m).BeginArray() }
func (m *Map) EnterArray() Value       { panic("system error") }
func (m *Map) EndArray(Value)          { panic("system error") }
func (m *Map) Kind() vector.Kind       { return vector.KindMap }
func (m *Map) Len() uint32             { return uint32(len(m.Offsets)) - 1 }
func (*Map) Error() error              { return nil }
