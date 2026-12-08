package vector

import (
	"github.com/superdb/super"
)

type Named struct {
	Typ *super.TypeNamed
	Any
}

func NewNamed(typ *super.TypeNamed, v Any) Any {
	return &Named{Typ: typ, Any: v}
}

func (n *Named) Type() super.Type {
	return n.Typ
}

// Under returns v with any named or ref vectors around it removed.
func Under(v Any) Any {
	for {
		switch n := v.(type) {
		case *Named:
			v = n.Any
		case *Ref:
			v = n.Any
		default:
			return v
		}
	}
}
