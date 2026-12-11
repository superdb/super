package op

import (
	"uuid"

	"github.com/superdb/super"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/vector"
)

// Deref is the deref function, which evaluates to the row of a table that a
// ref refers to (see super.TypeRef), i.e., the row whose primary key is the
// ref's key, or none if the table has no such row.  The rows of a table are
// found with the Lookup that resolve returns for the table's ID.  A null is
// passed through, as is an error, an option derefs its value (and a none or
// an option none is none), a value of a named type derefs its underlying
// value, and a value that's not a ref is an error.
type Deref struct {
	sctx    *super.Context
	resolve func(uuid.UUID) (*Lookup, error)
	arg     expr.Evaluator
}

func NewDeref(sctx *super.Context, resolve func(uuid.UUID) (*Lookup, error), arg expr.Evaluator) *Deref {
	return &Deref{sctx: sctx, resolve: resolve, arg: arg}
}

func (d *Deref) Eval(this vector.Any) vector.Any {
	vec := d.arg.Eval(this)
	n := vec.Len()
	out := make([]super.Value, n)
	// The keys of the refs to each table and their slots.
	type refs struct {
		keys  []super.Value
		slots []uint32
	}
	tables := make(map[uuid.UUID]*refs)
	var order []uuid.UUID
	var b scode.Builder
	for slot := range n {
		val, isNone := refValue(vector.ValueAt(&b, vec, slot))
		if isNone {
			out[slot] = super.None
			continue
		}
		ref, ok := val.Type().(*super.TypeRef)
		switch {
		case val.IsError() || val.IsNull():
			out[slot] = val.Copy()
		case !ok:
			out[slot] = d.sctx.WrapError("deref: not a ref", val.Copy())
		default:
			r, ok := tables[ref.Table]
			if !ok {
				r = &refs{}
				tables[ref.Table] = r
				order = append(order, ref.Table)
			}
			// The key has the ref's key type, as in the table.
			r.keys = append(r.keys, super.NewValue(ref.Type, val.Bytes()).Copy())
			r.slots = append(r.slots, slot)
		}
	}
	for _, table := range order {
		r := tables[table]
		rows, err := d.get(table, r.keys)
		for k, slot := range r.slots {
			switch {
			case err != nil:
				out[slot] = d.sctx.NewErrorf("deref: %s", err)
			case rows[k] == nil:
				out[slot] = super.None
			default:
				out[slot] = *rows[k]
			}
		}
	}
	builder := vector.NewDynamicValueBuilder()
	for _, val := range out {
		builder.Write(val)
	}
	return builder.Build(d.sctx)
}

// refValue returns val with any named types, unions, and options around a
// ref removed and true if val is a none or an option none.
func refValue(val super.Value) (super.Value, bool) {
	for {
		switch typ := val.Type().(type) {
		case *super.TypeNamed:
			val = super.NewValue(typ.Type, val.Bytes())
		case *super.TypeUnion:
			val = val.DeunionIntoNameds()
		case *super.TypeOption:
			// A some derefs its value and a none is none.
			inner, bytes := typ.Decode(val.Bytes())
			if inner == nil {
				return val, true
			}
			val = super.NewValue(inner, bytes)
		default:
			// A none (e.g., from ?. on an absent field) is none.
			return val, typ == super.TypeNone
		}
	}
}

func (d *Deref) get(table uuid.UUID, keys []super.Value) ([]*super.Value, error) {
	lookup, err := d.resolve(table)
	if err != nil {
		return nil, err
	}
	return lookup.Get(keys)
}
