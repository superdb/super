package loader

import (
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/vector"
	"uuid"
)

// Named is a vector of a named type, whose locators are its kind and the
// locators of the vector of its inner type.
type Named struct {
	Node
	Name   string
	Values Shadow
}

func (n *Named) project(loader *FrameLoader, projection field.Projection) vector.Any {
	vec := project(loader, n.Values, projection)
	if len(projection) != 0 && !projection.HasTypes() && !projection.HasAsserts() {
		// The projection may change the underlying type, so the name doesn't
		// apply.  Don't bind the name to the projected type since that would
		// conflict with its actual type in sctx.
		return vec
	}
	// The name may already be bound to a different type in sctx, in which
	// case just return the inner vector.
	named, err := loader.sctx.LookupTypeNamed(n.Name, vec.Type())
	if err != nil {
		return vec
	}
	return vector.NewNamed(named, vec)
}

// Ref is a vector of a ref type, whose locators are its kind and the
// locators of the vector of its keys.
type Ref struct {
	Node
	Table  uuid.UUID
	Values Shadow
}

func (r *Ref) project(loader *FrameLoader, projection field.Projection) vector.Any {
	vec := project(loader, r.Values, projection)
	if len(projection) != 0 && !projection.HasTypes() && !projection.HasAsserts() {
		// As for a named type, the projection may change the key type.
		return vec
	}
	return vector.NewRef(loader.sctx.LookupTypeRef(r.Table, vec.Type()), vec)
}

// Error is an error vector, whose locators are its kind and the locators of
// its values.
type Error struct {
	Node
	Values Shadow
}

func (e *Error) project(loader *FrameLoader, projection field.Projection) vector.Any {
	vec := project(loader, e.Values, projection)
	typ := loader.sctx.LookupTypeError(vec.Type())
	return vector.NewError(typ, vec)
}

// Enum is an enum vector, whose locators are its kind, count, and the segment
// of its uint64 values.
type Enum struct {
	Node
	Symbols []string
	Values  *Uint
}

func (e *Enum) project(loader *FrameLoader, projection field.Projection) vector.Any {
	enum := loader.sctx.LookupTypeEnum(e.Symbols)
	if projection.TypesOnly() {
		return vector.NewTypeOnly(enum, e.Length)
	}
	vec := e.Values.project(loader, projection).(*vector.Uint)
	return &vector.Enum{Uint: vec, Typ: enum}
}
