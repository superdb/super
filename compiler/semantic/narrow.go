package semantic

import (
	"fmt"
	"slices"
	"strings"

	"github.com/superdb/super"
	"github.com/superdb/super/compiler/semantic/sem"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/runtime/sam/expr/coerce"
	"github.com/superdb/super/sup"
)

// narrow returns typ, the type of the input of a filter with predicate e,
// narrowed to the types of the values for which e may be true, so the
// operators downstream of the filter are checked with a more precise type,
// e.g., after "where is_ok(a)", a field a that may be missing in typ is not
// missing.  Narrowing is like type narrowing in TypeScript and handles
// predicates of these forms, where p is a field path (including a SQL
// column reference):
//
//   - A and B, which narrows by A and then by B,
//   - A or B, which fuses the types narrowed by A and by B,
//   - is_ok(p), which removes the error, missing, none, and null types of p,
//   - is_error(p), which narrows the type of p to its error and missing types,
//   - has(p, "k"), which removes the missing type of field k of p and, when p
//     is a union, the records without field k and the types that aren't a
//     record, map, or type (but not the error and null types of p.k since a
//     field with an error or null value is present),
//   - not is_error(p), which removes the error and missing types of p,
//   - typeof(p) == <T>, which narrows the type of p to T (including when T
//     is one of the types fused in the type of p, e.g., <{x:int64}> for a
//     record type {x:int64|missing,y:int64|missing}),
//   - is(p, <T>), which narrows like typeof(p) == <T> but also keeps the
//     types of p for which the type assertion p.(T) succeeds (e.g., a union
//     type with member T),
//   - kind(p) == "<kind>", which removes the types of p whose kind
//     (see the kind function) isn't <kind>,
//   - p IS NOT NULL, which removes the error, missing, and null types of p,
//   - a comparison of p (e.g., p > 1), which removes the error, missing, and
//     null types of p since a comparison with such a value is an error
//     or null and a filter drops values for which its predicate isn't true,
//     and
//   - p IN <expr>, which removes the error, missing, none, and null types of
//     p for the same reason.
//
// A missing field is an error at runtime (or null for a SQL column
// reference), so missing is treated as an error type.
//
// When the type of p is a union, these remove the union's member types.
// When p is a field of a record that's a member of a union, a member for
// which the predicate can't be true (e.g., a record without the field) is
// removed from the union.  Other forms of predicates don't narrow typ.
// A named type is narrowed in the same way but stays distinct from any
// unnamed type since its values keep their type (see narrowNamed).
//
// Negations of predicates generally don't narrow since a union value's type
// is its union type in kind() and typeof() but the type checker can't tell a
// union type from the union of the types of fused values (e.g., the union
// in a fused record type), whose kind() and typeof() are their actual types.
// is_error() and has(), however, apply to the value inside a union, so their
// negations are safe: not has(p, "k") narrows the type of field k of p to
// missing (e.g., removing the records with field k from a union of records).
func (c *checker) narrow(typ super.Type, e sem.Expr) super.Type {
	return c.narrowBy(typ, e, false)
}

// narrowAnd returns typ narrowed for the right-hand side of lhs and rhs.
// When the and is a value rather than a filter, the right-hand side matters
// when lhs is true or null (since null and error is an error), so a
// predicate that's null for a null operand (a comparison or IN) can't remove
// null.
func (c *checker) narrowAnd(typ super.Type, lhs sem.Expr) super.Type {
	return c.narrowBy(typ, lhs, true)
}

// narrowBy is narrow where orNull means e may be true or null.
func (c *checker) narrowBy(typ super.Type, e sem.Expr, orNull bool) super.Type {
	if typ == nil || hasUnknown(typ) {
		return typ
	}
	cmpKeep, inKeep := isComparable, isPresent
	if orNull {
		cmpKeep, inKeep = notErrorLike, notErrorLike
	}
	switch e := e.(type) {
	case *sem.BinaryExpr:
		switch op := strings.ToLower(e.Op); op {
		case "and":
			return c.narrowBy(c.narrowBy(typ, e.LHS, orNull), e.RHS, orNull)
		case "or":
			lhs := defuse(c.narrowBy(typ, e.LHS, orNull))
			rhs := defuse(c.narrowBy(typ, e.RHS, orNull))
			if lhs == defuse(typ) || rhs == defuse(typ) {
				// One side doesn't narrow.
				return typ
			}
			if lhs == rhs {
				return lhs
			}
			return c.fuse([]super.Type{lhs, rhs})
		case "in":
			if ref, ok := plainPath(e.LHS); ok {
				return c.narrowPath(typ, ref, inKeep)
			}
		case "==":
			if ref, target, ok := c.typeofTest(e); ok {
				return c.narrowIs(typ, ref, target, false)
			}
			if kind, ref, ok := kindTest(e); ok {
				return c.narrowPath(typ, ref, func(t super.Type) bool {
					return hasKind(t, kind)
				})
			}
			fallthrough
		case "!=", "<", "<=", ">", ">=":
			if ref, ok := isOkTest(e); ok {
				return c.narrowPath(typ, ref, isPresent)
			}
			for _, operand := range []sem.Expr{e.LHS, e.RHS} {
				if ref, ok := plainPath(operand); ok {
					typ = c.narrowPath(typ, ref, cmpKeep)
				}
			}
		}
	case *sem.CallExpr:
		switch {
		case e.Tag == "is" && len(e.Args) == 2:
			ref, ok := plainPath(e.Args[0])
			target := c.typeOfTypeLiteral(e.Args[1])
			if ok && target != nil {
				return c.narrowIs(typ, ref, target, true)
			}
		case e.Tag == "is_error" && len(e.Args) == 1:
			if ref, ok := plainPath(e.Args[0]); ok {
				return c.narrowPath(typ, ref, isErrorLike)
			}
		case e.Tag == "has" && len(e.Args) == 2:
			if ref, key, ok := hasTest(e); ok {
				return c.refinePath(typ, ref, c.withField(key))
			}
		}
	case *sem.UnaryExpr:
		if e.Op != "!" {
			break
		}
		switch operand := e.Operand.(type) {
		case *sem.IsNullExpr:
			// IS NULL of an error is the error, so NOT of it is too.
			if ref, ok := plainPath(operand.Expr); ok {
				return c.narrowNotError(typ, ref, func(t super.Type) bool {
					return notErrorLike(t) && coerce.Under(t) != super.TypeNull
				})
			}
		case *sem.CallExpr:
			if operand.Tag == "is_error" && len(operand.Args) == 1 {
				if ref, ok := plainPath(operand.Args[0]); ok {
					return c.narrowNotError(typ, ref, notErrorLike)
				}
			}
			if operand.Tag == "has" && len(operand.Args) == 2 {
				if ref, key, ok := hasTest(operand); ok {
					return c.refinePath(typ, ref, c.withoutField(key))
				}
			}
		}
	}
	return typ
}

// narrowCase returns typ, the type of the input of a case of a switch
// operator, narrowed by the case.  expr is the expression of the switch (nil
// if each case is a predicate) and val is the value or predicate of the case
// (nil for a default case), e.g., the path of the case "record" of switch
// kind(this) is checked only with the record types of typ.  A switch on an
// expression matches a case by the bytes of the value without its type
// (e.g., null matches case "") so only a switch on kind(p), whose values are
// strings, narrows.  The cases are tested in order so a later case could be
// narrowed by the failure of the earlier ones, but that would take narrowing
// by the negation of a predicate, which generally isn't safe (see narrow).
func (c *checker) narrowCase(typ super.Type, expr, val sem.Expr) super.Type {
	if val == nil {
		return typ
	}
	if expr == nil {
		return c.narrow(typ, val)
	}
	test := sem.NewBinaryExpr(nil, "==", expr, val)
	if _, _, ok := kindTest(test); ok {
		return c.narrow(typ, test)
	}
	return typ
}

// narrowPath returns typ with the type of the value at path narrowed to the
// member types for which keep is true.  When no value of typ can have a
// value at path for which keep is true, it returns typ unchanged since
// the filter drops every value.
func (c *checker) narrowPath(typ super.Type, path field.Chain, keep func(super.Type) bool) super.Type {
	return c.refinePath(typ, path, func(t super.Type) (super.Type, bool) {
		return t, keep(t) && !(c.narrowsNamed && c.isUnion(t))
	})
}

// narrowNotError is narrowPath for a predicate that's true for a missing value
// of a named union since such a value, unlike other missing values, isn't an
// error to is_error() or IS NULL.
func (c *checker) narrowNotError(typ super.Type, path field.Chain, keep func(super.Type) bool) super.Type {
	return c.refinePath(typ, path, func(t super.Type) (super.Type, bool) {
		if c.isUnion(t) {
			return t, !c.narrowsNamed || hasMissing(t)
		}
		return t, keep(t)
	})
}

// refinePath is like narrowPath but the type of the value at path is
// replaced by the type returned by refine, which returns false if no value
// of the type satisfies the predicate.
func (c *checker) refinePath(typ super.Type, path field.Chain, refine refiner) super.Type {
	if out, ok := c.narrowAt(defuse(typ), path, refine); ok {
		return out
	}
	return typ
}

// A refiner returns the type of the values of typ that may satisfy a
// predicate (typ itself for a predicate that only removes types) and false if
// none do.  The only union types passed to a refiner are named.  If it returns
// false for one, it's called for each of the union's member types unless the
// type it returns is nil.
type refiner func(typ super.Type) (super.Type, bool)

// narrowAt is refinePath without the fallback and returns false if no value
// of typ can satisfy refine at path.
func (c *checker) narrowAt(typ super.Type, path field.Chain, keep refiner) (super.Type, bool) {
	typ = defuse(typ)
	if hasUnknown(typ) {
		return typ, true
	}
	switch t := typ.(type) {
	case *super.TypeNamed:
		c.filtersNamed = true
		if len(path) == 0 {
			if out, ok := keep(typ); ok || out == nil || !c.isUnion(typ) {
				return c.narrowNamed(t, out), ok
			}
		}
		out, ok := c.narrowAt(t.Type, path, keep)
		return c.narrowNamed(t, out), ok
	case *super.TypeRef:
		// A ref keeps its type, which says what table it refers to, but
		// we can tell if no value of it satisfies keep.
		c.filtersNamed = true
		if len(path) == 0 {
			if out, ok := keep(typ); ok || out == nil || !c.isUnion(typ) {
				return typ, ok
			}
		}
		_, ok := c.narrowAt(t.Type, path, keep)
		return typ, ok
	}
	if u, ok := coerce.Under(typ).(*super.TypeUnion); ok {
		// A value of a union type is a value of one of its member types.
		var types []super.Type
		changed := false
		for _, t := range u.Types {
			out, ok := c.narrowAt(t, path, keep)
			if !ok {
				changed = true
				continue
			}
			if out != t {
				changed = true
			}
			types = append(types, out)
		}
		switch {
		case len(types) == 0:
			return nil, false
		case !changed:
			return typ, true
		}
		return c.unionOf(super.Flatten(types)), true
	}
	if len(path) == 0 {
		return keep(typ)
	}
	switch t := coerce.Under(typ).(type) {
	case *super.TypeRecord:
		if path[0].Nullish {
			// A missing value of a SQL column reference is null.
			keep = missingAsNull(keep)
		}
		k, ok := t.IndexOfField(path[0].ID)
		if !ok {
			_, ok := c.narrowAt(super.TypeMissing, path[1:], keep)
			return typ, ok
		}
		ftype, ok := c.narrowAt(t.Fields[k].Type, path[1:], keep)
		if !ok {
			return nil, false
		}
		if ftype == t.Fields[k].Type {
			return typ, true
		}
		fields := append([]super.Field(nil), t.Fields...)
		fields[k] = super.NewField(fields[k].Name, ftype)
		rec, err := c.t.sctx.LookupTypeRecord(fields)
		if err != nil {
			return typ, true
		}
		return rec, true
	case *super.TypeOfMissing:
		// A field of a missing value is missing.
		_, ok := keep(typ)
		return typ, ok
	}
	// We don't know the type of the value at path (e.g., a field of a map
	// or an error), so leave typ as is.
	return typ, true
}

// narrowIs returns typ with the type of the value at path narrowed by
// typeof(path) == <target>, which is true only for a value whose type is
// target, or, if assert is true, by is(path, <target>), which is true for a
// value for which the type assertion path.(target) succeeds.
func (c *checker) narrowIs(typ super.Type, path field.Chain, target super.Type, assert bool) super.Type {
	// If the type at path is target itself (e.g., a union type), the
	// value's type is target, so narrowAt must not split it into members.
	if out, ok := c.narrowWhole(defuse(typ), path, target); ok {
		return out
	}
	if _, ok := target.(*super.TypeUnion); ok && !assert {
		// narrowAt splits unions into their members, none of which is
		// target, so we can't narrow.
		return typ
	}
	// A missing value is error("missing") at runtime.
	errMissing := c.t.sctx.LookupTypeError(super.TypeString)
	return c.refinePath(typ, path, func(t super.Type) (super.Type, bool) {
		switch {
		case c.widen(t) == target || isMissingType(t) && target == errMissing:
			return t, true
		case c.isUnion(t):
			// The members of the named union t are tested next unless
			// t is itself a member of the union target.
			if !assert && c.narrowsNamed {
				// typeof() of a value of t is t, never the type
				// of a member.
				return nil, false
			}
			return t, assert && isMember(c.widen(t), target)
		case assert && assertsType(c.widen(t), target):
			// A type assertion doesn't change the value's type.
			return t, true
		case fits(target, c.widen(t)):
			// t is a fused type (e.g., a record with fields that
			// may be missing) of which target may be a member.
			return target, true
		}
		if u, ok := coerce.Under(target).(*super.TypeUnion); ok && assert {
			// t may be a fused type of which members of the union
			// target are members, and is() is true for them.
			var members []super.Type
			for _, m := range u.Types {
				if fits(m, c.widen(t)) {
					members = append(members, m)
				}
			}
			if len(members) > 0 {
				return c.fuse(members), true
			}
		}
		return nil, false
	})
}

// assertsType returns true if the type assertion of a value of type typ to
// target succeeds (see expr.TypeAssert), i.e., if typ is target or a member
// of the union type target, or if typ is a union or option type and the
// assertion of its member or some value does.
func assertsType(typ, target super.Type) bool {
	if typ == target || isMember(typ, target) {
		return true
	}
	switch typ := coerce.Under(typ).(type) {
	case *super.TypeUnion:
		return slices.ContainsFunc(typ.Types, func(t super.Type) bool {
			return assertsType(t, target)
		})
	case *super.TypeOption:
		return assertsType(typ.Type, target)
	}
	return false
}

// isMember returns true if target is a union type with member typ.
func isMember(typ, target super.Type) bool {
	u, ok := coerce.Under(target).(*super.TypeUnion)
	return ok && slices.Contains(u.Types, typ)
}

// fits returns true if a value of type typ, which may be a fused type (whose
// unions are the types of its values and whose missing fields are absent
// from them), may have type target.
func fits(target, typ super.Type) bool {
	typ = defuse(typ)
	if typ == target || hasUnknown(typ) {
		return true
	}
	if u, ok := typ.(*super.TypeUnion); ok {
		for _, t := range u.Types {
			if fits(target, t) {
				return true
			}
		}
		return false
	}
	switch typ := typ.(type) {
	case *super.TypeRecord:
		rec, ok := target.(*super.TypeRecord)
		if !ok {
			return false
		}
		for _, f := range rec.Fields {
			k, ok := typ.IndexOfField(f.Name)
			if !ok || !fits(f.Type, typ.Fields[k].Type) {
				return false
			}
		}
		// A field of typ that's not in target must be missing.
		for _, f := range typ.Fields {
			if _, ok := rec.IndexOfField(f.Name); !ok && !fits(super.TypeMissing, f.Type) {
				return false
			}
		}
		return true
	case *super.TypeArray:
		arr, ok := target.(*super.TypeArray)
		return ok && fits(arr.Type, typ.Type)
	case *super.TypeSet:
		set, ok := target.(*super.TypeSet)
		return ok && fits(set.Type, typ.Type)
	case *super.TypeMap:
		m, ok := target.(*super.TypeMap)
		return ok && fits(m.KeyType, typ.KeyType) && fits(m.ValType, typ.ValType)
	}
	return false
}

// narrowWhole returns typ unchanged and true if the type of the value at path
// in every record type of typ is target.
func (c *checker) narrowWhole(typ super.Type, path field.Chain, target super.Type) (super.Type, bool) {
	at := typ
	for _, elem := range path {
		rec, ok := coerce.Under(defuse(at)).(*super.TypeRecord)
		if !ok {
			return nil, false
		}
		k, ok := rec.IndexOfField(elem.ID)
		if !ok {
			return nil, false
		}
		at = rec.Fields[k].Type
	}
	if c.widen(defuse(at)) == target {
		return typ, true
	}
	return nil, false
}

// narrowNamed returns the type of the values of named whose underlying types
// are narrowed to inner.  Such values still have type named, so the narrowed
// type is another named type, which is distinct from inner and from which
// widen recovers the type of the values.
func (c *checker) narrowNamed(named *super.TypeNamed, inner super.Type) super.Type {
	if !c.narrowsNamed || inner == nil || inner == named || inner == named.Type {
		return named
	}
	if orig, ok := c.narrowed[named]; ok {
		return c.narrowNamed(orig, inner)
	}
	// The NUL keeps the name from being that of a type in the query or its
	// input.
	name := fmt.Sprintf("%s\x00%d", named.Name, super.TypeID(inner))
	narrowed, err := c.t.sctx.LookupTypeNamed(name, inner)
	if err != nil {
		return named
	}
	c.narrowed[narrowed] = named
	return narrowed
}

// widen returns typ with any narrowed types in it (see narrowNamed) replaced
// by the named types that they narrow, i.e., the type that values of type typ
// actually have, for comparison with other types.
func (c *checker) widen(typ super.Type) super.Type {
	if len(c.narrowed) == 0 {
		return typ
	}
	return c.rewrite(typ, func(typ super.Type) super.Type {
		if named, ok := typ.(*super.TypeNamed); ok {
			if orig, ok := c.narrowed[named]; ok {
				return orig
			}
		}
		return nil
	})
}

// mergeNarrowed returns typ, a fused type, with the members of any union in it
// that narrow the same named type merged into one, as when the branches of a
// switch narrow it differently and are then combined.
func (c *checker) mergeNarrowed(typ super.Type) super.Type {
	if len(c.narrowed) == 0 {
		return typ
	}
	return c.rewrite(typ, func(typ super.Type) super.Type {
		u, ok := typ.(*super.TypeUnion)
		if !ok {
			return nil
		}
		var types []super.Type
		for _, t := range u.Types {
			wide := c.widen(t)
			k := slices.IndexFunc(types, func(prev super.Type) bool {
				return c.widen(prev) == wide
			})
			if k < 0 {
				types = append(types, t)
				continue
			}
			a, aok := types[k].(*super.TypeNamed)
			b, bok := t.(*super.TypeNamed)
			if aok && bok {
				types[k] = c.narrowNamed(a, c.fuse([]super.Type{a.Type, b.Type}))
			} else {
				types[k] = wide
			}
		}
		if len(types) == len(u.Types) {
			return nil
		}
		return c.mergeNarrowed(c.unionOf(types))
	})
}

// isUnion returns true if typ is a union type, a named union type, or the
// result of narrowing a named union type, even to a single member.
func (c *checker) isUnion(typ super.Type) bool {
	if named, ok := typ.(*super.TypeNamed); ok {
		if orig, ok := c.narrowed[named]; ok {
			typ = orig
		}
	}
	_, ok := coerce.Under(typ).(*super.TypeUnion)
	return ok
}

// layers returns the types that a value of type typ matches: the type of the
// value and, when it's a named union narrowed to a single member, the types
// that the member matches.
func (c *checker) layers(typ super.Type) []super.Type {
	types := []super.Type{c.widen(typ)}
	if named, ok := typ.(*super.TypeNamed); ok && c.narrowed[named] != nil && c.isUnion(typ) {
		types = append(types, c.layers(named.Type)...)
	}
	return types
}

// typeOfTypeLiteral returns the type of e if e is a type expression or a
// literal type value and nil otherwise.
func (c *checker) typeOfTypeLiteral(e sem.Expr) super.Type {
	if prim, ok := e.(*sem.PrimitiveExpr); ok {
		val, err := sup.ParseValue(c.t.sctx, prim.Value)
		if err != nil || val.Type() != super.TypeType {
			return nil
		}
		typ, err := c.t.sctx.LookupByValue(val.Bytes())
		if err != nil {
			return nil
		}
		return typ
	}
	return c.typeOfTypeExpr(e)
}

// plainPath returns the chain of e if e is a field reference (or this) whose
// chain has no ?. elements.  (An element of a SQL column reference is
// nullish, i.e., it's null rather than missing when the field is absent.)
func plainPath(e sem.Expr) (field.Chain, bool) {
	this, ok := e.(*sem.ThisExpr)
	if !ok {
		return nil, false
	}
	for _, elem := range this.Chain {
		if elem.Noneish {
			return nil, false
		}
	}
	return this.Chain, true
}

// hasTest returns the path p and the key k if call is has(p, "k"), where p is
// a plain path and "k" is a string literal.
func hasTest(call *sem.CallExpr) (field.Chain, string, bool) {
	ref, ok := plainPath(call.Args[0])
	if !ok {
		return nil, "", false
	}
	prim, ok := call.Args[1].(*sem.PrimitiveExpr)
	if !ok {
		return nil, "", false
	}
	val, err := sup.ParseValue(super.NewContext(), prim.Value)
	if err != nil || !val.IsString() {
		return nil, "", false
	}
	return ref, val.AsString(), true
}

// withField returns a refiner for has(p, key): a record type with field key
// is narrowed to the values where the field isn't missing, and a record type
// without the field is removed, as is any type has() can't be true for, i.e.,
// any but a record, a map, or a type value (whose record type has() tests).
func (c *checker) withField(key string) refiner {
	return func(t super.Type) (super.Type, bool) {
		if c.isUnion(t) {
			return t, false
		}
		switch under := coerce.Under(t).(type) {
		case *super.TypeRecord:
			k, ok := under.IndexOfField(key)
			if !ok {
				return nil, false
			}
			ftype, ok := c.withoutTypes(defuse(under.Fields[k].Type), isMissingType)
			if !ok {
				return nil, false
			}
			if ftype == under.Fields[k].Type {
				return t, true
			}
			fields := slices.Clone(under.Fields)
			fields[k] = super.NewField(fields[k].Name, ftype)
			out, err := c.t.sctx.LookupTypeRecord(fields)
			if err != nil {
				return t, true
			}
			return out, true
		case *super.TypeMap, *super.TypeOfType:
			return t, true
		}
		return nil, false
	}
}

// withoutField returns a refiner for not has(p, key): a record type whose
// field key may be missing is replaced by the record type without the field,
// and one whose field key can't be missing is removed since has() is true for
// all of its values.  has() is false for any other type (e.g., a map without
// the key or a value that isn't a record), which is kept.
func (c *checker) withoutField(key string) refiner {
	return func(t super.Type) (super.Type, bool) {
		if c.isUnion(t) {
			return t, !c.narrowsNamed
		}
		rec, ok := coerce.Under(t).(*super.TypeRecord)
		if !ok {
			return t, true
		}
		k, ok := rec.IndexOfField(key)
		if !ok {
			return t, true
		}
		if !hasMissing(rec.Fields[k].Type) {
			return nil, false
		}
		fields := slices.Delete(slices.Clone(rec.Fields), k, k+1)
		out, err := c.t.sctx.LookupTypeRecord(fields)
		if err != nil {
			return t, true
		}
		return out, true
	}
}

// isOkTest returns the path p if e is the translation of is_ok(p), i.e.,
// (ok(p) ?? none) != none.
func isOkTest(e *sem.BinaryExpr) (field.Chain, bool) {
	if e.Op != "!=" {
		return nil, false
	}
	coalesce, ok := e.LHS.(*sem.BinaryExpr)
	if !ok || coalesce.Op != "??" || !isNoneLiteral(coalesce.RHS) || !isNoneLiteral(e.RHS) {
		return nil, false
	}
	call, ok := coalesce.LHS.(*sem.CallExpr)
	if !ok || call.Tag != "ok" || len(call.Args) != 1 {
		return nil, false
	}
	return plainPath(call.Args[0])
}

func isNoneLiteral(e sem.Expr) bool {
	p, ok := e.(*sem.PrimitiveExpr)
	return ok && p.Value == "none"
}

// typeofTest returns path p and type T if e is typeof(p) == <T> or
// <T> == typeof(p).
func (c *checker) typeofTest(e *sem.BinaryExpr) (field.Chain, super.Type, bool) {
	call, lit := e.LHS, e.RHS
	if _, ok := lit.(*sem.CallExpr); ok {
		call, lit = lit, call
	}
	typeofCall, ok := call.(*sem.CallExpr)
	if !ok || typeofCall.Tag != "typeof" || len(typeofCall.Args) != 1 {
		return nil, nil, false
	}
	path, ok := plainPath(typeofCall.Args[0])
	if !ok {
		return nil, nil, false
	}
	target := c.typeOfTypeLiteral(lit)
	return path, target, target != nil
}

// kindTest returns the kind and path p if e is kind(p) == "<kind>" or
// "<kind>" == kind(p).
func kindTest(e *sem.BinaryExpr) (string, field.Chain, bool) {
	call, lit := e.LHS, e.RHS
	if _, ok := lit.(*sem.CallExpr); ok {
		call, lit = lit, call
	}
	kindCall, ok := call.(*sem.CallExpr)
	if !ok || kindCall.Tag != "kind" || len(kindCall.Args) != 1 {
		return "", nil, false
	}
	prim, ok := lit.(*sem.PrimitiveExpr)
	if !ok {
		return "", nil, false
	}
	val, err := sup.ParseValue(super.NewContext(), prim.Value)
	if err != nil || !val.IsString() {
		return "", nil, false
	}
	path, ok := plainPath(kindCall.Args[0])
	return val.AsString(), path, ok
}

// hasKind returns true if a value of type typ (but not a union type) may
// have the kind kind according to the kind function.
func hasKind(typ super.Type, kind string) bool {
	if kind == "union" {
		// A fused type's union types are the types of its values but
		// a union value's kind is "union", so we can't tell.
		return true
	}
	if isMissingType(typ) {
		// A missing value is an error at runtime.
		return kind == "error"
	}
	if coerce.Under(typ) == super.TypeType {
		// The kind of a type value is the kind of its type.
		return true
	}
	return coerce.Under(typ).Kind().String() == kind
}

// isPresent returns true if a value of type typ may satisfy is_ok(), i.e.,
// it's not an error, missing, none, or null.
func isPresent(typ super.Type) bool {
	return !isErrorType(typ) && !isMissingType(typ) && !isNoneishType(typ)
}

// isErrorLike returns true if a value of type typ may be an error, which
// includes a missing value.
func isErrorLike(typ super.Type) bool {
	return isErrorType(typ) || isMissingType(typ)
}

func notErrorLike(typ super.Type) bool {
	return !isErrorLike(typ)
}

// missingAsNull returns keep for a value that's null when it's missing.
func missingAsNull(keep refiner) refiner {
	return func(t super.Type) (super.Type, bool) {
		if isMissingType(t) {
			_, ok := keep(super.TypeNull)
			return t, ok
		}
		return keep(t)
	}
}

// isComparable returns true if a value of type typ may be true in a comparison,
// i.e., it's not an error, missing, or null.
func isComparable(typ super.Type) bool {
	return !isErrorType(typ) && !isMissingType(typ) && coerce.Under(typ) != super.TypeNull
}
