package expr

import (
	"fmt"
	"slices"

	"github.com/superdb/super"
	"github.com/superdb/super/pkg/field"
	samfunc "github.com/superdb/super/runtime/sam/expr/function"
	"github.com/superdb/super/sup"
	"github.com/superdb/super/vector"
)

type This struct{}

func (*This) Eval(val vector.Any) vector.Any {
	return val
}

type DotExpr struct {
	sctx    *super.Context
	defuse  *SuperDefuse
	entity  Evaluator
	key     string
	noneish bool
	nullish bool
	// missingNone is true when an absent field evaluates to a plain none
	// rather than an error (see UnnestMissingAsNone).
	missingNone bool
	okPush      bool
	hasSuper    samfunc.SuperChecker
	mapKeyEq    *Compare
	// deref is true when this DotExpr's result is consumed only by
	// another DotExpr, which rips super values and unions from its input
	// before accessing a field.  This lets eval skip preserving the
	// super or union wrapper of a field's value.
	deref bool
}

func NewDotExpr(sctx *super.Context, record Evaluator, field string, noneish, nullish bool) *DotExpr {
	if inner, ok := record.(*DotExpr); ok {
		inner.deref = true
	}
	return &DotExpr{
		sctx:     sctx,
		defuse:   NewSuperDefuse(sctx),
		entity:   record,
		key:      field,
		noneish:  noneish,
		nullish:  nullish,
		mapKeyEq: NewLenientCompare(sctx, "=="),
	}
}

// UnnestMissingAsNone makes e, the expression of an unnest operator, evaluate
// an absent field to a plain none, which unnest drops, so a missing value
// produces no values (as null and a plain none do).  If e is a record
// expression (for a named unnest or one with a with clause), it's the value
// of the record's first field, the one unnested, that's changed.
func UnnestMissingAsNone(e Evaluator) {
	switch e := e.(type) {
	case *DotExpr:
		e.missingNone = true
	case *recordExpr:
		if len(e.elems) > 0 {
			if f, ok := e.elems[0].(*FieldElem); ok {
				UnnestMissingAsNone(f.Expr)
			}
		}
	}
}

func NewDottedExpr(sctx *super.Context, f field.Chain) Evaluator {
	ret := Evaluator(&This{})
	for _, elem := range f {
		ret = NewDotExpr(sctx, ret, elem.ID, elem.Noneish, elem.Nullish)
	}
	return ret
}

func (d *DotExpr) Eval(vec vector.Any) vector.Any {
	return vector.Apply(vector.ApplyRipSupers|vector.ApplyRipUnions|vector.ApplyRipOptions, d.eval, d.entity.Eval(vec))
}

func (d *DotExpr) eval(vecs ...vector.Any) vector.Any {
	vec := vecs[0]
	switch vec := vector.Under(vec).(type) {
	case *vector.Null:
		return vec
	case *vector.Const:
		out := d.eval(vec.Any)
		switch out.(type) {
		case *vector.View, *vector.Dynamic, *vector.Union, *vector.Const:
			// A constant's value must be a flat, single-value
			// vector, e.g., not the view of a map lookup or the
			// dynamic of a union-valued map's values.
			return vector.Pick(out, make([]uint32, vec.Len()))
		}
		return vector.NewConst(out, vec.Len())
	case *vector.Missing:
		if d.noneish {
			return vec
		}
		return d.noFieldErr(vec)
	case *vector.Option:
		// This is either a pure some or a pure none since we called
		// Apply with RipOptions.  For option nones with ?. access, the
		// result is a plain none, which ?. has handled, so it disappears
		// from a record expression (e.g., {y:e?.f} has no field y), an
		// array, or a map and must otherwise be handled with ??.
		if _, ok := vec.Any.(*vector.None); ok {
			if d.noneish {
				return d.noneOfField(vec)
			}
			return d.noneErr(vec)
		}
		return d.eval(vec.Any)
	case *vector.None:
		// A bare none (e.g., from ok()) is handled like an option none.
		if d.noneish {
			return vec
		}
		return d.noneErr(vec)
	case *vector.Record:
		i, ok := vec.Typ.IndexOfField(d.key)
		if !ok {
			return d.missing(vec)
		}
		out := vec.Fields[i]
		if _, ok := out.(*vector.Missing); ok {
			// A missing field (e.g., from a projection of a record type
			// without the field) is the same as no field.
			return d.missing(vec)
		}
		if !hasUnionMissing(out) {
			return out
		}
		if d.deref {
			if out, ok := d.replaceMissingInUnion(out); ok {
				return out
			}
		}
		return vector.Apply(vector.ApplyDefuseMissings, func(vecs ...vector.Any) vector.Any {
			unripped := vecs[0]
			ripped := vecs[1]
			if _, ok := ripped.(*vector.Missing); ok {
				return d.missing(ripped)
			}
			return unripped
		}, vector.AddNoRip(out), out)
	case *vector.TypeValue:
		return d.derefTypeValue(vec)
	case *vector.Map:
		keyVec := vector.NewConstString(d.key, vec.Len())
		if super.TypeUnder(vec.Typ.KeyType) != super.TypeString {
			return indexMap(d.mapKeyEq, vec, keyVec)
		}
		// A key that isn't in a map with string keys is handled like a
		// field that isn't in a record.
		vals, absent := lookupMap(d.mapKeyEq, vec, keyVec)
		if len(absent) > 0 {
			return vector.Combine(vals, absent, d.missing(vector.Pick(vec, absent)))
		}
		return vals
	case *vector.View:
		return vector.Pick(d.eval(vec.Any), vec.Index)
	case *vector.Error:
		return vec
	}
	return vector.NewStringError(d.sctx, fmt.Sprintf("cannot access field '%s' of %s", d.key, kindName(vec.Type())), vec.Len())
}

// missing returns the result of accessing field d.key where it is missing
// from the values of vec: null for nullish expressions, a plain none for
// e?.f, which ?. has handled, or for the value of an unnest operator, and
// otherwise an error.
func (d *DotExpr) missing(vec vector.Any) vector.Any {
	if d.nullish {
		return vector.NewNull(vec.Len())
	}
	if d.noneish || d.missingNone {
		return vector.NewNone(vec.Len())
	}
	return d.noFieldErr(vec)
}

// replaceMissingInUnion handles a field value that is a union, or a super value of a
// union, with a missing member when the result will only be dereferenced by
// another DotExpr.  It returns a Dynamic over the union's tags and values with
// the missing values replaced by nulls (for nullish access) or errors.  This
// reuses the union's tags and values as is, so unlike the general path, it does
// no per-slot work.
func (d *DotExpr) replaceMissingInUnion(vec vector.Any) (vector.Any, bool) {
	var union *vector.Union
	switch vec := vec.(type) {
	case *vector.Union:
		union = vec
	case *vector.Super:
		union, _ = vec.Values.(*vector.Union)
	}
	if union == nil {
		return nil, false
	}
	dynamic := union.Dynamic()
	k := slices.IndexFunc(dynamic.Values, func(vec vector.Any) bool {
		return vec.Type() == super.TypeMissing
	})
	if k < 0 {
		return nil, false
	}
	values := slices.Clone(dynamic.Values)
	values[k] = d.missing(values[k])
	return vector.NewDynamic(dynamic.Tags, values), true
}

// noneOfField returns a plain none vector for e?.f where vec is an option
// none.  ?. handles only the none, so it's an error, as it would be for a
// some, if the option's type has no field d.key.
func (d *DotExpr) noneOfField(vec *vector.Option) vector.Any {
	switch t := super.TypeUnder(vec.Typ.Type).(type) {
	case *super.TypeRecord:
		if _, ok := t.TypeOfField(d.key); !ok {
			return d.noFieldErr(vec)
		}
	case *super.TypeMap, *super.TypeUnion, *super.TypeSuper:
	default:
		return vector.NewStringError(d.sctx, fmt.Sprintf("cannot access field '%s' of %s", d.key, kindName(t)), vec.Len())
	}
	return vector.NewNone(vec.Len())
}

// derefTypeValue returns the type of field d.key for each type value in vec.
// See derefType.
func (d *DotExpr) derefTypeValue(vec *vector.TypeValue) vector.Any {
	var errs []uint32
	typvals := vector.NewTypeValueEmpty(d.sctx)
	for i := range vec.Len() {
		if typ := derefType(d.sctx, vec.Value(i), d.key); typ != nil {
			typvals.Append(typ)
			continue
		}
		errs = append(errs, i)
	}
	if len(errs) > 0 {
		msg := fmt.Sprintf("no such field '%s'", sup.QuotedName(d.key))
		if len(errs) == int(vec.Len()) {
			return vector.NewWrappedError(d.sctx, msg, vec)
		}
		return vector.NewCombinedError(d.sctx, msg, typvals, vec, errs)
	}
	return typvals
}

// derefType returns the type of field key in typ or nil if there is no
// such field.  The dot navigates through named, option, super, and error
// types and into the element types of arrays and sets, so, e.g.,
// <[{a:{b:string}}]>.a.b is <string>.  A map type has no fields since its
// keys aren't known.  For a union, the
// result is the union of the field's types in the union's types that have
// the field.
func derefType(sctx *super.Context, typ super.Type, key string) super.Type {
	switch typ := typ.(type) {
	case *super.TypeNamed:
		return derefType(sctx, typ.Type, key)
	case *super.TypeRef:
		return derefType(sctx, typ.Type, key)
	case *super.TypeRecord:
		if t, ok := typ.TypeOfField(key); ok {
			return t
		}
	case *super.TypeArray:
		return derefType(sctx, typ.Type, key)
	case *super.TypeSet:
		return derefType(sctx, typ.Type, key)
	case *super.TypeUnion:
		return unionOfTypes(sctx, typ, func(typ super.Type) super.Type {
			return derefType(sctx, typ, key)
		})
	case *super.TypeSuper:
		return derefType(sctx, typ.Type, key)
	case *super.TypeOption:
		return derefType(sctx, typ.Type, key)
	case *super.TypeError:
		return derefType(sctx, typ.Type, key)
	}
	return nil
}

// unionOfTypes returns the union of the types that f returns for the types of
// union, ignoring nil results, or nil if all of the results are nil.
func unionOfTypes(sctx *super.Context, union *super.TypeUnion, f func(super.Type) super.Type) super.Type {
	var types []super.Type
	for _, t := range union.Types {
		out := f(t)
		if out == nil {
			continue
		}
		if u, ok := out.(*super.TypeUnion); ok {
			types = append(types, u.Types...)
		} else {
			types = append(types, out)
		}
	}
	types = super.UniqueTypes(types)
	switch len(types) {
	case 0:
		return nil
	case 1:
		return types[0]
	}
	return sctx.MustLookupTypeUnion(types)
}

func (d *DotExpr) noneErr(vec vector.Any) *vector.Error {
	return vector.NewStringError(d.sctx, fmt.Sprintf("cannot access field '%s' of none (use ?. or ok())", d.key), vec.Len())
}

func (d *DotExpr) noFieldErr(on vector.Any) *vector.Error {
	return vector.NewStringError(d.sctx, fmt.Sprintf("no such field %s", sup.QuotedName(d.key)), on.Len())
}

func kindName(typ super.Type) string {
	switch t := super.TypeUnder(typ).(type) {
	case *super.TypeRecord:
		return "record"
	case *super.TypeArray:
		return "array"
	case *super.TypeSet:
		return "set"
	case *super.TypeMap:
		return "map"
	case *super.TypeEnum:
		return "enum"
	case *super.TypeUnion:
		return "union"
	case *super.TypeOption:
		return "option"
	default:
		return sup.FormatType(t) // int64, time, ip, null, ...
	}
}

func hasUnionMissing(vec vector.Any) bool {
	switch vec := vec.(type) {
	case *vector.Union:
		return hasMissing(vec.Dynamic())
	case *vector.Super:
		return hasUnionMissing(vec.Values)
	case *vector.Dynamic:
		return slices.ContainsFunc(vec.Values, hasUnionMissing)
	case *vector.View:
		return hasUnionMissing(vec.Any)
	}
	return false
}

func hasMissing(vec vector.Any) bool {
	switch vec := vec.(type) {
	case *vector.Missing:
		return vec.Len() > 0
	case *vector.Union:
		return hasMissing(vec.Dynamic())
	case *vector.Super:
		return hasMissing(vec.Values)
	case *vector.Dynamic:
		return slices.ContainsFunc(vec.Values, hasMissing)
	}
	return false
}
