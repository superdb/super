package op

import (
	"slices"
	"uuid"

	"github.com/superdb/super"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vbuild"
)

// Resolve is the resolve function, which evaluates to its argument with each
// ref in it (see super.TypeRef) replaced by the row of the table it refers
// to, or by an error if the table has no row with the ref's key.  Refs in
// the rows aren't resolved, so resolve replaces one level of refs.  As for
// Deref, the rows of a table are found with the Lookup that resolve returns
// for the table's ID, and refs to each table are looked up together.  A
// value whose type has no refs is returned as is, as is an error, and a
// value of a named type that has refs loses its name, since the types of
// its resolved refs differ from those of the refs.
type Resolve struct {
	sctx    *super.Context
	resolve func(uuid.UUID) (*Lookup, error)
	arg     expr.Evaluator
	defuse  *expr.SuperDefuse
}

func NewResolve(sctx *super.Context, resolve func(uuid.UUID) (*Lookup, error), arg expr.Evaluator) *Resolve {
	return &Resolve{
		sctx:    sctx,
		resolve: resolve,
		arg:     arg,
		defuse:  expr.NewSuperDefuse(sctx),
	}
}

func (r *Resolve) Eval(this vector.Any) vector.Any {
	return r.walk(r.defuse.Eval(r.arg.Eval(this)))
}

// walk returns vec with its refs replaced by their rows.  The result may be
// a vector.Dynamic (e.g., if refs resolve to rows of different types).
func (r *Resolve) walk(vec vector.Any) vector.Any {
	if d, ok := vec.(*vector.Dynamic); ok {
		values := make([]vector.Any, len(d.Values))
		for k, val := range d.Values {
			if val != nil {
				values[k] = r.walk(val)
			}
		}
		return flattenDynamic(vector.NewDynamic(d.Tags, values))
	}
	if !hasRef(vec.Type()) {
		return vec
	}
	switch vec := vector.PushViewOrConst(vec).(type) {
	case *vector.Ref:
		return r.lookup(vec)
	case *vector.Named:
		// The resolved value isn't a value of the named type.
		return r.walk(vec.Any)
	case *vector.Record:
		fields := make([]vector.Any, len(vec.Fields))
		types := make([]super.Field, len(vec.Fields))
		for k, f := range vec.Fields {
			fields[k] = r.single(r.walk(f))
			types[k] = super.NewField(vec.Typ.Fields[k].Name, fields[k].Type())
		}
		typ := r.sctx.MustLookupTypeRecord(types)
		return vector.NewRecord(typ, fields, vec.Len())
	case *vector.Array:
		inner := r.single(r.walk(vec.Values))
		return vector.NewArray(r.sctx.LookupTypeArray(inner.Type()), vec.Offsets, inner)
	case *vector.Set:
		inner := r.single(r.walk(vec.Values))
		return vector.NewSet(r.sctx.LookupTypeSet(inner.Type()), vec.Offsets, inner)
	case *vector.Map:
		keys := r.single(r.walk(vec.Keys))
		vals := r.single(r.walk(vec.Values))
		return vector.NewMap(r.sctx.LookupTypeMap(keys.Type(), vals.Type()), vec.Offsets, keys, vals)
	case *vector.Union:
		return r.walk(vec.Dynamic())
	case *vector.Option:
		return r.option(vec)
	case *vector.View:
		return vector.Pick(r.walk(vec.Any), vec.Index)
	case *vector.Dict:
		index := make([]uint32, len(vec.Index))
		for k, i := range vec.Index {
			index[k] = uint32(i)
		}
		return vector.Pick(r.walk(vec.Any), index)
	case *vector.Const:
		return vector.Pick(r.walk(vec.Any), make([]uint32, vec.Len()))
	default:
		return vec
	}
}

// option resolves the refs in the values of an option.
func (r *Resolve) option(vec *vector.Option) vector.Any {
	switch some := vec.Any.(type) {
	case *vector.None:
		return vec
	case *vector.Dynamic:
		inner := r.single(r.walk(some.Values[0]))
		none := some.Values[1].(*vector.None)
		return vector.NewOption(r.sctx.LookupTypeOption(inner.Type()), some.Tags, inner, none)
	default:
		inner := r.single(r.walk(some))
		return vector.NewOptionSome(r.sctx.LookupTypeOption(inner.Type()), inner)
	}
}

// single returns vec as a vector of one type, i.e., a vector.Dynamic as a
// union of its types.
func (r *Resolve) single(vec vector.Any) vector.Any {
	d, ok := vec.(*vector.Dynamic)
	if !ok {
		return vec
	}
	merged := vbuild.MergeSameTypesInDynamic(vector.FlattenUnions(d))
	if d, ok := merged.(*vector.Dynamic); ok {
		return vector.NewUnionFromDynamic(r.sctx, d)
	}
	return merged
}

// flattenDynamic returns d with the values of any of its values that are
// vector.Dynamics (e.g., the rows of the refs in a union) as its own values.
func flattenDynamic(d *vector.Dynamic) *vector.Dynamic {
	if !slices.ContainsFunc(d.Values, func(vec vector.Any) bool {
		_, ok := vec.(*vector.Dynamic)
		return ok
	}) {
		return d
	}
	bases := make([]uint32, len(d.Values))
	inners := make([]*vector.Dynamic, len(d.Values))
	var values []vector.Any
	for k, val := range d.Values {
		bases[k] = uint32(len(values))
		if inner, ok := val.(*vector.Dynamic); ok {
			inner = flattenDynamic(inner)
			inners[k] = inner
			values = append(values, inner.Values...)
		} else {
			values = append(values, val)
		}
	}
	forward := d.ForwardTagMap()
	tags := make([]uint32, len(d.Tags))
	for slot, tag := range d.Tags {
		if inner := inners[tag]; inner != nil {
			tags[slot] = bases[tag] + inner.Tags[forward[slot]]
		} else {
			tags[slot] = bases[tag]
		}
	}
	return vector.NewDynamic(tags, values)
}

// lookup returns the rows that the refs in vec refer to.
func (r *Resolve) lookup(vec *vector.Ref) vector.Any {
	n := vec.Len()
	keys := make([]super.Value, n)
	var b scode.Builder
	for slot := range n {
		// The key has the ref's key type, as in the table.
		keys[slot] = vector.ValueAt(&b, vec.Any, slot).Copy()
	}
	var rows []*super.Value
	lookup, err := r.resolve(vec.Typ.Table)
	if err == nil {
		rows, err = lookup.Get(keys)
	}
	builder := vector.NewDynamicValueBuilder()
	for slot, key := range keys {
		switch {
		case err != nil:
			builder.Write(r.sctx.NewErrorf("resolve: %s", err))
		case rows[slot] == nil:
			ref := super.NewValue(vec.Typ, key.Bytes())
			builder.Write(r.sctx.WrapError("resolve: no such key", ref))
		default:
			builder.Write(*rows[slot])
		}
	}
	return builder.Build(r.sctx)
}

// hasRef returns true if values of type typ may have refs that resolve
// replaces, i.e., outside of errors.
func hasRef(typ super.Type) bool {
	switch typ := typ.(type) {
	case *super.TypeRef:
		return true
	case *super.TypeNamed:
		return hasRef(typ.Type)
	case *super.TypeRecord:
		for _, f := range typ.Fields {
			if hasRef(f.Type) {
				return true
			}
		}
	case *super.TypeArray:
		return hasRef(typ.Type)
	case *super.TypeSet:
		return hasRef(typ.Type)
	case *super.TypeMap:
		return hasRef(typ.KeyType) || hasRef(typ.ValType)
	case *super.TypeUnion:
		for _, t := range typ.Types {
			if hasRef(t) {
				return true
			}
		}
	case *super.TypeOption:
		return hasRef(typ.Type)
	}
	return false
}
