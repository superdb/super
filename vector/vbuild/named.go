package vbuild

import (
	"github.com/superdb/super"
	"github.com/superdb/super/vector"
)

type namedBuilder struct {
	typ  *super.TypeNamed
	vals Builder
}

func newNamedBuilder(typ *super.TypeNamed) Builder {
	return &namedBuilder{typ: typ}
}

func (n *namedBuilder) Write(vec vector.Any) {
	if vec.Len() == 0 {
		return
	}
	if n.vals == nil {
		n.vals = New(n.typ.Type)
	}
	n.vals.Write(vec.(*vector.Named).Any)
}

func (n *namedBuilder) Build() vector.Any {
	var vec vector.Any
	if n.vals != nil {
		vec = n.vals.Build()
	} else {
		vec = vector.NewEmpty(n.typ.Type)
	}
	return vector.NewNamed(n.typ, vec)
}

type refBuilder struct {
	typ  *super.TypeRef
	vals Builder
}

func newRefBuilder(typ *super.TypeRef) Builder {
	return &refBuilder{typ: typ}
}

func (r *refBuilder) Write(vec vector.Any) {
	if vec.Len() == 0 {
		return
	}
	if r.vals == nil {
		r.vals = New(r.typ.Type)
	}
	r.vals.Write(vec.(*vector.Ref).Any)
}

func (r *refBuilder) Build() vector.Any {
	var vec vector.Any
	if r.vals != nil {
		vec = r.vals.Build()
	} else {
		vec = vector.NewEmpty(r.typ.Type)
	}
	return vector.NewRef(r.typ, vec)
}
