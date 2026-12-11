package bsup

import (
	"io"

	"github.com/superdb/super"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/vector"
	"golang.org/x/sync/errgroup"
)

// NamedEncoder encodes a vector of a named or ref type, whose locators are
// those of the vector of the underlying type.
type NamedEncoder struct {
	encoder Encoder
	typ     super.Type
}

func NewNamedEncoder(typedefs *TypeDefs, named *vector.Named) Encoder {
	return newWrappedEncoder(typedefs, named.Typ, named.Any)
}

func NewRefEncoder(typedefs *TypeDefs, ref *vector.Ref) Encoder {
	return newWrappedEncoder(typedefs, ref.Typ, ref.Any)
}

func newWrappedEncoder(typedefs *TypeDefs, typ super.Type, inner vector.Any) Encoder {
	e := &NamedEncoder{typ: typ}
	if _, ok := inner.(*vector.Empty); !ok {
		e.encoder = NewEncoder(typedefs, inner)
	}
	return e
}

func (n *NamedEncoder) Encode(group *errgroup.Group) {
	if n.encoder != nil {
		n.encoder.Encode(group)
	}
}

func (n *NamedEncoder) Locate(w *LocatorWriter) {
	if n.encoder == nil {
		// An empty named or ref vector is an empty const.
		w.WriteKind(KindConst)
		w.WriteCount(0)
		w.Value(nil)
		return
	}
	w.WriteKind(KindPlain)
	w.Locate(n.encoder)
}

func (n *NamedEncoder) Stats(path field.Path, fn CollectStatsFunc) {
	if n.encoder != nil {
		n.encoder.Stats(path, fn)
	}
}

func (n *NamedEncoder) Emit(w io.Writer) error {
	if n.encoder != nil {
		return n.encoder.Emit(w)
	}
	return nil
}
