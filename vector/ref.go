package vector

import (
	"github.com/superdb/super"
)

// Ref is a vector of refs to the rows of a table, i.e., the vector of their
// keys with a ref type (see super.TypeRef).
type Ref struct {
	Typ *super.TypeRef
	Any
}

func NewRef(typ *super.TypeRef, v Any) Any {
	return &Ref{Typ: typ, Any: v}
}

func (r *Ref) Type() super.Type {
	return r.Typ
}
