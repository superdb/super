package jsonvec

import (
	"encoding/json"

	"github.com/bytedance/sonic/ast"
)

type Builder interface {
	ast.Visitor
	Value() Value
}

var _ Builder = (*builder)(nil)

type builder struct {
	stack []Value
	// nodes parallels stack with the MapPaths node of each value's path
	// when there are map paths.
	nodes []*pathNode
}

func NewBuilder() Builder {
	return &builder{
		stack: []Value{Unknown{}},
	}
}

// NewMapBuilder returns a Builder that builds the objects at the paths in
// maps as maps.
func NewMapBuilder(maps *MapPaths) Builder {
	b := &builder{stack: []Value{Unknown{}}}
	if maps != nil && maps.root != nil {
		b.nodes = []*pathNode{maps.root}
	}
	return b
}

func (b *builder) Reset() {
	b.stack = b.stack[:1]
	if b.nodes != nil {
		b.nodes = b.nodes[:1]
	}
}

func (b *builder) OnNull() error {
	b.stack[len(b.stack)-1] = b.tos().OnNull()
	return nil
}

func (b *builder) OnBool(v bool) error {
	b.stack[len(b.stack)-1] = b.tos().OnBool(v)
	return nil
}

func (b *builder) OnInt64(v int64, _ json.Number) error {
	b.stack[len(b.stack)-1] = b.tos().OnInt(v)
	return nil
}

func (b *builder) OnFloat64(v float64, _ json.Number) error {
	b.stack[len(b.stack)-1] = b.tos().OnFloat(v)
	return nil
}

func (b *builder) OnString(v string) error {
	b.stack[len(b.stack)-1] = b.tos().OnString(v)
	return nil
}

// The map paths are tracked only if there are any so that the builder's
// per-key work isn't slowed down when there aren't.

func (b *builder) OnObjectBegin(capacity int) error {
	if b.nodes == nil {
		b.stack[len(b.stack)-1] = b.tos().BeginRecord()
		b.push(nil)
		return nil
	}
	n := b.nodes[len(b.nodes)-1]
	if n.isMapNode() {
		b.stack[len(b.stack)-1] = b.tos().BeginMap()
	} else {
		b.stack[len(b.stack)-1] = b.tos().BeginRecord()
	}
	b.pushNode(nil, n)
	return nil
}

func (b *builder) OnObjectKey(name string) error {
	if b.nodes == nil {
		b.stack = b.stack[:len(b.stack)-1]
		v := b.tos().Field(name)
		b.push(v)
		return v.Error()
	}
	b.pop()
	v := b.tos().Field(name)
	b.pushNode(v, b.nodes[len(b.nodes)-1].field(name))
	return v.Error()
}

func (b *builder) OnObjectEnd() error {
	b.pop()
	b.tos().EndRecord()
	return nil
}

func (b *builder) OnArrayBegin(capacity int) error {
	b.stack[len(b.stack)-1] = b.tos().BeginArray()
	if b.nodes == nil {
		b.push(b.tos().EnterArray())
		return nil
	}
	b.pushNode(b.tos().EnterArray(), b.nodes[len(b.nodes)-1].elemNode())
	return nil
}

func (b *builder) OnArrayEnd() error {
	inner := b.pop()
	b.tos().EndArray(inner)
	return nil
}

func (b *builder) Value() Value {
	return b.stack[0]
}

func (b *builder) tos() Value {
	return b.stack[len(b.stack)-1]
}

func (b *builder) push(val Value) {
	b.stack = append(b.stack, val)
}

// pushNode pushes val and, if there are map paths, its path's node.
func (b *builder) pushNode(val Value, n *pathNode) {
	b.stack = append(b.stack, val)
	if b.nodes != nil {
		b.nodes = append(b.nodes, n)
	}
}

func (b *builder) pop() Value {
	v := b.tos()
	b.stack = b.stack[:len(b.stack)-1]
	if b.nodes != nil {
		b.nodes = b.nodes[:len(b.nodes)-1]
	}
	return v
}
