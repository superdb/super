package semantic

import (
	"errors"
	"fmt"
	"slices"
	"strings"

	"github.com/superdb/super"
	"github.com/superdb/super/compiler/ast"
	"github.com/superdb/super/compiler/semantic/sem"
	"github.com/superdb/super/runtime/sam/expr/coerce"
	samfunc "github.com/superdb/super/runtime/sam/expr/function"
	"github.com/superdb/super/sup"
)

type checker struct {
	t        *translator
	checked  map[super.Type]super.Type
	unknown  super.Type
	estack   []errlist
	hasSuper samfunc.SuperChecker
	// narrowsNamed is true if named types are narrowed, filtersNamed is set
	// when a predicate applies to a value that may have a named type, and
	// narrowed maps each type created by narrowNamed to the named type that
	// it narrows.
	narrowsNamed bool
	filtersNamed bool
	narrowed     map[*super.TypeNamed]*super.TypeNamed
}

func newChecker(t *translator) *checker {
	return &checker{
		t:        t,
		unknown:  super.TypeAny,
		checked:  make(map[super.Type]super.Type),
		narrowed: make(map[*super.TypeNamed]*super.TypeNamed),
	}
}

func (c *checker) seq(typ super.Type, seq sem.Seq) super.Type {
	for len(seq) > 0 {
		typ = defuse(typ)
		if fork, ok := seq[0].(*sem.ForkOp); ok && len(seq) >= 2 {
			if join, ok := seq[1].(*sem.JoinOp); ok {
				typ = c.join(c.fork(typ, fork), join)
				seq = seq[2:]
				continue
			}
		}
		if swtch, ok := seq[0].(*sem.SwitchOp); ok && len(seq) >= 2 {
			if join, ok := seq[1].(*sem.JoinOp); ok {
				typ = c.join(c.swtch(typ, swtch), join)
				seq = seq[2:]
				continue
			}
		}
		typ = c.op(typ, seq[0])
		seq = seq[1:]
	}
	return typ
}

func (c *checker) op(typ super.Type, op sem.Op) super.Type {
	switch op := op.(type) {
	//
	// Scanners first
	//
	case *sem.FileScan:
		if op.Type == nil {
			return c.unknown
		}
		return op.Type
	case *sem.TableScan:
		if op.Type == nil {
			return c.unknown
		}
		return op.Type
	case *sem.HTTPScan:
		if op.Type == nil {
			return c.unknown
		}
		return op.Type
	case *sem.RobotScan,
		*sem.DBMetaScan,
		*sem.TableMetaScan,
		*sem.CommitMetaScan,
		*sem.DeleteScan:
		return c.unknown
	case *sem.MaterializedScan:
		return c.t.materializedDefs[op.Tag].typ
	case *sem.NullScan:
		return super.TypeNull
	//
	// Ops in alphabetical oder
	//
	case *sem.AggregateOp:
		aggPaths := c.assignments(typ, op.Aggs)
		keyPaths := c.assignments(typ, op.Keys)
		for k, path := range keyPaths {
			c.groupKey(op.Keys[k].RHS, path.typ)
			keyPaths[k].typ = c.unwrapOptions(path.typ)
		}
		return c.pathsToType(append(keyPaths, aggPaths...))
	case *sem.BadOp:
		return c.unknown
	case *sem.CountOp:
		var elems []sem.RecordElem
		if op.Expr != nil {
			elems = append(elems, op.Expr.(*sem.RecordExpr).Elems...)
		}
		elems = append(elems, &sem.FieldElem{
			Name:  op.Alias,
			Value: sem.NewLiteral(op, super.NewUint64(0), c.t.defs),
		})
		return c.recordElems(typ, elems)
	case *sem.CutOp:
		return c.pathsToType(c.assignments(typ, op.Args))
	case *sem.DebugOp:
		c.expr(typ, op.Expr)
		return typ
	case *sem.DistinctOp:
		c.expr(typ, op.Expr)
		return typ
	case *sem.DropOp:
		drops := c.lvalsToPaths(op.Args)
		if drops == nil {
			return c.unknown
		}
		return c.dropPaths(typ, drops)
	case *sem.FilterOp:
		c.boolean(op.Expr, c.expr(typ, op.Expr))
		return c.narrow(typ, op.Expr)
	case *sem.ForkOp:
		return c.fuse(c.fork(typ, op))
	case *sem.FuseOp:
		return typ
	case *sem.HeadOp:
		return typ
	case *sem.LoadOp:
		return c.unknown
	case *sem.MergeOp:
		c.sortExprs(typ, op.Exprs)
		return typ
	case *sem.JoinOp:
		c.error(op, errors.New("join requires two inputs"))
		return c.unknown
	case *sem.OutputOp:
		return typ
	case *sem.PassOp:
		return typ
	case *sem.PutOp:
		return c.putPaths(typ, c.assignments(typ, op.Args))
	case *sem.RenameOp:
		// TBD
		return c.unknown
	case *sem.SkipOp:
		return typ
	case *sem.SortOp:
		return typ
	case *sem.SwitchOp:
		return c.fuse(c.swtch(typ, op))
	case *sem.TailOp:
		return typ
	case *sem.TopOp:
		c.sortExprs(typ, op.Exprs)
		return typ
	case *sem.UniqOp:
		return typ
	case *sem.UnnestOp:
		return c.seq(c.unnest(op.Expr, c.expr(typ, op.Expr), op.Field), op.Body)
	case *sem.ValuesOp:
		return c.values(c.exprs(typ, op.Exprs))
	default:
		panic(op)
	}
}

func (c *checker) fork(typ super.Type, fork *sem.ForkOp) []super.Type {
	var types []super.Type
	for _, seq := range fork.Paths {
		types = append(types, c.seq(typ, seq))
	}
	return types
}

func (c *checker) swtch(typ super.Type, op *sem.SwitchOp) []super.Type {
	var types []super.Type
	exprType := c.expr(typ, op.Expr)
	for _, cs := range op.Cases {
		c.expr(exprType, cs.Expr)
		types = append(types, c.seq(c.narrowCase(typ, op.Expr, cs.Expr), cs.Path))
	}
	return types
}

func (c *checker) join(types []super.Type, op *sem.JoinOp) super.Type {
	if len(types) != 2 {
		c.error(op, errors.New("join requires two query inputs"))
	}
	typ := c.t.sctx.MustLookupTypeRecord([]super.Field{
		super.NewField(op.LeftAlias, types[0]),
		super.NewField(op.RightAlias, types[1]),
	})
	c.expr(typ, op.Cond)
	return c.joinType(op.Style, op.LeftAlias, op.RightAlias, types[0], types[1])
}

// joinType returns the type of the values produced by a join of the given
// style.  An unmatched value of an outer join has no field for the other
// side, so that side may be missing, and an anti join produces only the
// left values.
func (c *checker) joinType(style, leftAlias, rightAlias string, left, right super.Type) super.Type {
	switch style {
	case "left":
		right = c.orMissing(right)
	case "right":
		left = c.orMissing(left)
	case "anti":
		return c.t.sctx.MustLookupTypeRecord([]super.Field{
			super.NewField(leftAlias, left),
		})
	}
	return c.t.sctx.MustLookupTypeRecord([]super.Field{
		super.NewField(leftAlias, left),
		super.NewField(rightAlias, right),
	})
}

// orMissing returns the type of a field of type typ that may be missing.
func (c *checker) orMissing(typ super.Type) super.Type {
	if hasUnknown(typ) {
		return typ
	}
	typ = defuse(typ)
	if hasMissing(typ) {
		return typ
	}
	types := super.Flatten([]super.Type{typ, super.TypeMissing})
	return c.t.sctx.MustLookupTypeSuper(c.t.sctx.MustLookupTypeUnion(types))
}

// unnest returns the type of the values produced by unnesting a value of type
// typ or, if field isn't empty, by unnesting the field named field of a record
// of type typ and copying its other fields to each unnested value.
func (c *checker) unnest(loc ast.Node, typ super.Type, field string) super.Type {
	c.pushErrs()
	var ok bool
	if field != "" {
		typ, ok = c.unnestField(loc, typ, field)
	} else {
		typ, ok = c.unnestCheck(loc, typ)
	}
	errs := c.popErrs()
	if !ok {
		c.keepErrs(errs)
	}
	if typ == nil {
		// The value is always a plain none, so there are no values.
		return c.unknown
	}
	return typ
}

// unnestElem returns the type of the values unnested from an array or set
// with element type typ (or nil if there are none), which are those of typ
// without plain none since unnest drops plain nones as values does.
func (c *checker) unnestElem(typ super.Type) super.Type {
	if out, ok := c.withoutPlainNone(typ); ok {
		return out
	}
	return nil
}

func (c *checker) unnestCheck(loc ast.Node, typ super.Type) (super.Type, bool) {
	if isUnknown(typ) {
		return c.unknown, true
	}
	if typ == super.TypeNone {
		// A plain none produces no values.
		return nil, true
	}
	switch typ := coerce.Under(typ).(type) {
	case *super.TypeError:
		c.error(loc, errors.New("unnested record cannot be an error"))
		return c.unknown, false
	case *super.TypeUnion:
		var types []super.Type
		var ok bool
		for _, t := range typ.Types {
			typ, tok := c.unnestCheck(loc, t)
			if tok {
				if typ != nil {
					types = append(types, typ)
				}
				ok = true
			}
		}
		return c.fuse(types), ok
	case *super.TypeOption:
		return c.unnestCheck(loc, typ.Type)
	case *super.TypeArray:
		return c.unnestElem(typ.Type), true
	case *super.TypeSet:
		return c.unnestElem(typ.Type), true
	default:
		c.error(loc, errors.New("unnest value must be an array or set"))
		return c.unknown, false
	}
}

// unnestField returns the type of the records produced by unnesting the field
// named field of a record of type typ, which has the type of the field's
// elements, and copying the record's other fields.
func (c *checker) unnestField(loc ast.Node, typ super.Type, field string) (super.Type, bool) {
	rec, ok := coerce.Under(typ).(*super.TypeRecord)
	if !ok {
		return c.unknown, true
	}
	k, ok := rec.IndexOfField(field)
	if !ok {
		return c.unknown, true
	}
	elemType, ok := c.unnestCheck(loc, rec.Fields[k].Type)
	if elemType == nil {
		return nil, ok
	}
	fields := slices.Clone(rec.Fields)
	fields[k].Type = elemType
	out, err := c.t.sctx.LookupTypeRecord(fields)
	if err != nil {
		return c.unknown, ok
	}
	return out, ok
}

// assignments returns a set of paths where the LHS is a dotted path. If LHS is more
// complex than a dotted path (e.g., depends on the input data, e.g., "put this[fld]:=10"),
// then the elems of that path slot is null.
func (c *checker) assignments(in super.Type, assignments []sem.Assignment) []pathType {
	var paths []pathType
	for _, a := range assignments {
		var path []string
		if this, ok := a.LHS.(*sem.ThisExpr); ok {
			path = this.Chain.Path()
		}
		typ := c.expr(in, a.RHS)
		paths = append(paths, pathType{path, typ})
	}
	return paths
}

func (c *checker) sortExprs(typ super.Type, exprs []sem.SortExpr) {
	for _, se := range exprs {
		c.expr(typ, se.Expr)
	}
}

func (c *checker) exprs(typ super.Type, exprs []sem.Expr) []super.Type {
	var types []super.Type
	for _, e := range exprs {
		types = append(types, c.expr(typ, e))
	}
	return types
}

func (c *checker) expr(typ super.Type, e sem.Expr) super.Type {
	//XXX for now, just deref any super types.  A project is to make
	// a mixed-static/super type checker that understands supers
	// are summary types and regular types are exact types.
	// question is to make mixed-type branches (e.g., case branches)
	// a super or a union.  Latter would impact the design of type-safety
	// semantics of dereferencing such values and should case allow None?
	typ = defuse(typ)
	switch e := e.(type) {
	case nil:
		return c.unknown
	case *sem.AggFunc:
		argType := typ
		if e.Filter != nil {
			c.notMissing(e.Filter, c.expr(typ, e.Filter))
			// The argument is evaluated only for the values where
			// the filter is true.
			argType = c.narrow(typ, e.Filter)
		}
		if e.Expr != nil {
			c.notMissing(e.Expr, c.expr(argType, e.Expr))
		}
		// XXX This will be handled in a subsequent PR where we add type signatures
		// to the package containing the agg func implementatons.
		return c.unknown
	case *sem.AggRef:
		// AggRef's should never appear here but they can show up when
		// we are traversing the demand exprs in a SQL SELECT where we
		// do not care about type checking (because ORDER BY will re-do
		// the type checks with the output scope available).
		return c.unknown
	case *sem.ArrayExpr:
		return c.array(c.arrayElems(typ, e.Elems))
	case *sem.BadExpr:
		return c.unknown
	case *sem.BinaryExpr:
		lhs := c.expr(typ, e.LHS)
		rhsIn := typ
		if strings.ToLower(e.Op) == "and" {
			// The right-hand side matters only when the left-hand
			// side is true or null (see narrowAnd).
			rhsIn = c.narrowAnd(typ, e.LHS)
		}
		rhs := c.expr(rhsIn, e.RHS)
		return c.binary(e.Op, e, e.LHS, e.RHS, lhs, rhs)
	case *sem.CallExpr:
		if e.Tag == "ok" {
			return c.ok(typ, e)
		}
		var types []super.Type
		for _, e := range e.Args {
			types = append(types, c.expr(typ, e))
		}
		if isBuiltin(e.Tag) {
			return c.callBuiltin(e, types)
		}
		return c.callFunc(e, types)
	case *sem.CondExpr:
		c.boolean(e.Cond, c.expr(typ, e.Cond))
		c.pushErrs()
		thenType := c.expr(c.narrow(typ, e.Cond), e.Then)
		thenErrs := c.popErrs()
		c.pushErrs()
		elseType := c.expr(typ, e.Else)
		elseErrs := c.popErrs()
		if len(thenErrs) != 0 && len(elseErrs) != 0 {
			c.error(thenErrs[0].loc, fmt.Errorf("no valid conditional branch found: %w", thenErrs[0].err))
			c.error(elseErrs[0].loc, fmt.Errorf("no valid conditional branch found: %w", elseErrs[0].err))
		}
		return c.fuse([]super.Type{thenType, elseType})
	case *sem.DotExpr:
		return c.deref(e.Node, c.expr(typ, e.LHS), e.RHS, e.Noneish)
	case *sem.IndexExpr:
		typ, _ := c.indexOf(e.Expr, e.Index, c.expr(typ, e.Expr), c.expr(typ, e.Index))
		return typ
	case *sem.IsNullExpr:
		c.expr(typ, e.Expr)
		return super.TypeBool
	case *sem.TypeAssertExpr:
		return c.typeAssert(c.expr(typ, e.Expr), e.Type)
	case *sem.MatchExpr:
		in := c.expr(typ, e.Expr)
		var targets, types []super.Type
		for _, mc := range e.Cases {
			targets = append(targets, c.typeOfTypeExpr(mc.Type))
			types = append(types, c.expr(c.caseInputType(typ, mc.Input), mc.Expr))
		}
		if e.Else != nil {
			types = append(types, c.expr(c.expr(typ, e.ElseInput), e.Else))
		}
		return c.matchType(in, targets, types, e.Else != nil)
	case *sem.MapCallExpr:
		containerType := c.expr(typ, e.Expr)
		elemType, ok := c.mapElemType(containerType)
		if !ok {
			c.error(e.Expr, errors.New("map entity must be an array or set"))
			return c.unknown
		}
		c.pushErrs()
		lambdaType := c.expr(elemType, e.Lambda)
		errs := c.popErrs()
		if len(errs) != 0 {
			c.error(errs[0].loc, fmt.Errorf("in function called from map: %w", errs[0].err))
		}
		return c.mapResultType(containerType, lambdaType)
	case *sem.MapExpr:
		// fuser could take type at a time instead of array
		var keyTypes, valTypes []super.Type
		for _, entry := range e.Entries {
			keyTypes = append(keyTypes, c.expr(typ, entry.Key))
			valTypes = append(valTypes, c.expr(typ, entry.Value))
		}
		return c.t.sctx.LookupTypeMap(c.fuse(keyTypes), c.fuse(valTypes))
	case *sem.PrimitiveExpr:
		val, err := sup.ParseValue(c.t.sctx, e.Value)
		if err != nil {
			return c.unknown
		}
		if !super.IsPrimitiveType(val.Type()) {
			panic(e)
		}
		return val.Type()
	case *sem.RecordExpr:
		return c.recordElems(typ, e.Elems)
	case *sem.RegexpMatchExpr:
		if !hasString(c.expr(typ, e.Expr)) {
			c.error(e.Expr, errors.New("string match must apply to type string"))
		}
		return super.TypeBool
	case *sem.RegexpSearchExpr:
		if !hasString(c.expr(typ, e.Expr)) {
			c.error(e.Expr, errors.New("string match must apply to type string"))
		}
		return super.TypeBool
	case *sem.SearchTermExpr:
		c.expr(typ, e.Expr)
		return super.TypeBool
	case *sem.SetExpr:
		return c.t.sctx.LookupTypeSet(c.arrayElems(typ, e.Elems))
	case *sem.SliceExpr:
		if e.From != nil {
			c.integer(e.From, c.expr(typ, e.From))
		}
		if e.To != nil {
			c.integer(e.To, c.expr(typ, e.To))
		}
		container := c.expr(typ, e.Expr)
		c.sliceable(e.Expr, container)
		return container
	case *sem.SubqueryExpr:
		return c.subquery(e, c.seq(typ, e.Body))
	case *sem.ThisExpr:
		return c.this(e.Node, e, typ)
	case *sem.TypeExpr:
		return super.TypeType
	case *sem.UnaryExpr:
		typ = c.expr(typ, e.Operand)
		switch e.Op {
		case "-":
			return c.negate(e.Operand, typ)
		case "!":
			c.boolean(e, typ)
			return super.TypeBool
		default:
			panic(e.Op)
		}
	default:
		panic(e)
	}
}

// subquery returns the type of subquery e whose body's output has type typ.
// A pipe subquery whose body may produce no values is none (see translator.mayBeEmpty).
// (A SQL subquery is null.)
func (c *checker) subquery(e *sem.SubqueryExpr, typ super.Type) super.Type {
	if e.Array {
		return c.t.sctx.LookupTypeArray(typ)
	}
	if e.SQL || !c.t.mayBeEmpty(e) {
		return typ
	}
	if typ == nil {
		return super.TypeNone
	}
	return c.orNone(typ)
}

func (c *checker) ok(typ super.Type, call *sem.CallExpr) super.Type {
	if len(call.Args) != 1 {
		panic(call)
	}
	c.pushErrs()
	typ = c.expr(typ, call.Args[0])
	return c.checkOk(typ, call, c.popErrs())
}

// checkOk returns the type of ok(e) where typ is the type of e and errs are
// the type errors found in e.  ok() turns an error or missing value into none,
// so the type errors in e aren't reported, and the value of ok(e) is either of
// one of the types of e that isn't an error or missing, or none.
//
// An error for a field access that can never succeed (see errNoSuchField) is
// reported nonetheless since it's almost certainly a mistake like a typo,
// which ok() would otherwise hide.
func (c *checker) checkOk(typ super.Type, call *sem.CallExpr, errs []errloc) super.Type {
	for _, e := range errs {
		if errors.Is(e.err, errNoSuchField) {
			c.error(e.loc, e.err)
		}
	}
	typ, ok := c.withoutTypes(defuse(typ), func(typ super.Type) bool {
		return isMissingType(typ) || isErrorType(typ)
	})
	if !ok {
		// The value is always an error or missing so ok() is always none.
		return super.TypeNone
	}
	return c.orNone(typ)
}

func isErrorType(typ super.Type) bool {
	_, ok := super.TypeUnder(defuse(typ)).(*super.TypeError)
	return ok
}

// orNone returns super(typ|none), the type of a value that is either of
// type typ or a bare none, as for ok(e), which the runtime produces as
// plain values of typ or none rather than as options.
func (c *checker) orNone(typ super.Type) super.Type {
	if hasUnknown(typ) {
		return typ
	}
	typ = defuse(typ)
	if coerce.Under(typ) == super.TypeNone {
		return typ
	}
	types := super.Flatten([]super.Type{typ, super.TypeNone})
	return c.t.sctx.MustLookupTypeSuper(c.t.sctx.MustLookupTypeUnion(types))
}

// withoutTypes returns typ with the types for which drop is true removed
// from it (from its members if it's a union).  It returns false if nothing
// is left.  A named union narrowed to one member is still a union to drop.
func (c *checker) withoutTypes(typ super.Type, drop func(super.Type) bool) (super.Type, bool) {
	u, ok := coerce.Under(typ).(*super.TypeUnion)
	if !ok {
		return typ, !drop(c.widen(typ))
	}
	var keep []super.Type
	for _, t := range u.Types {
		if !drop(c.widen(t)) {
			keep = append(keep, t)
		}
	}
	switch len(keep) {
	case 0:
		return nil, false
	case 1:
		return keep[0], true
	case len(u.Types):
		return typ, true
	}
	return c.union(keep), true
}

func isMissingType(typ super.Type) bool {
	return coerce.Under(typ) == super.TypeMissing
}

// isNoneType reports whether typ is the type of a plain none, which
// disappears from a record or array.  A none of a named type is a value.
func isNoneType(typ super.Type) bool {
	return defuse(typ) == super.TypeNone
}

// isNoneishType reports whether typ is a type whose values ?? replaces with
// its right-hand side.
func isNoneishType(typ super.Type) bool {
	switch coerce.Under(typ) {
	case super.TypeNone, super.TypeNull:
		return true
	}
	return false
}

// coalesce returns the type of lhs ?? rhs: the types of lhs that aren't
// none or null, with any options unwrapped, fused with the type of rhs.
func (c *checker) coalesce(lhs, rhs super.Type) super.Type {
	if hasUnknown(lhs) {
		return c.fuse([]super.Type{lhs, rhs})
	}
	var types []super.Type
	var noneish bool
	unwrap := func(t super.Type) {
		u := deoption(t)
		typ, ok := c.withoutTypes(u, isNoneishType)
		if !ok || typ != t {
			noneish = true
		}
		if ok {
			types = append(types, typ)
		}
	}
	if u, ok := coerce.Under(lhs).(*super.TypeUnion); ok {
		for _, t := range u.Types {
			unwrap(t)
		}
	} else {
		unwrap(lhs)
	}
	if !noneish {
		// lhs is never none or null so lhs ?? rhs is always lhs.
		return lhs
	}
	return c.fuse(append(types, rhs))
}

// defuse returns the supertype of a super type, where the supertype of
// super(all), the data model's type for a value of any type, is any.
func defuse(typ super.Type) super.Type {
	if typ, ok := typ.(*super.TypeSuper); ok {
		if typ.Type == super.TypeAll {
			return super.TypeAny
		}
		return typ.Type
	}
	return typ
}

var errMissing = errors.New("field may be missing (consider ok() or ?.)")
var errNone = errors.New("none not handled (consider ?? or ?.)")
var errOption = errors.New("option value not handled (consider ??)")

func (c *checker) binary(op string, loc, lloc, rloc ast.Node, lhs, rhs super.Type) super.Type {
	lhs = defuse(lhs)
	rhs = defuse(rhs)
	if op != "==" && op != "!=" && op != "??" {
		// The options of an ordering operator are checked by comparison.
		ordering := op == "<" || op == "<=" || op == ">" || op == ">="
		// in compares an option on its left-hand side by its payload
		// as == does.
		in := strings.EqualFold(op, "in") || strings.EqualFold(op, "not in")
		if hasMissing(lhs) {
			c.error(lloc, errMissing)
			return c.unknown
		}
		if hasOption(lhs) && !ordering && !in || hasNone(lhs) {
			c.error(lloc, fmt.Errorf("%s: %w", c.formatType(lhs), errNone))
			return c.unknown
		}
		if hasMissing(rhs) {
			c.error(rloc, errMissing)
			return c.unknown
		}
		if hasOption(rhs) && !ordering || hasNone(rhs) {
			c.error(rloc, fmt.Errorf("%s: %w", c.formatType(rhs), errNone))
			return c.unknown
		}
	}
	switch strings.ToLower(op) {
	case "and", "or":
		c.logical(lloc, rloc, lhs, rhs)
		return super.TypeBool
	case "in", "not in":
		c.in(loc, lloc, rloc, lhs, rhs)
		return super.TypeBool
	case "==", "!=", "<", "<=", ">", ">=":
		return c.comparison(op, loc, lhs, rhs)
	case "+":
		return c.plus(loc, lhs, rhs)
	case "-":
		return c.minus(lloc, rloc, lhs, rhs)
	case "*", "/", "%":
		return c.arithmetic(lloc, rloc, lhs, rhs)
	case "??":
		// ?? handles none (and null) but not a field that may be missing,
		// which ok() converts to none.  A value that is only ever missing
		// (e.g., the literal missing) passes through ?? unchanged.
		if !hasUnknown(lhs) && mayBeMissing(lhs) {
			c.error(lloc, errMissing)
			return c.unknown
		}
		return c.coalesce(lhs, rhs)
	default:
		panic(op)
	}
}

// negate checks the operand of unary minus as binary checks the operands of
// an arithmetic operator.
func (c *checker) negate(loc ast.Node, typ super.Type) super.Type {
	under := defuse(typ)
	if hasMissing(under) {
		c.error(loc, errMissing)
		return c.unknown
	}
	if hasOption(under) || hasNone(under) {
		c.error(loc, fmt.Errorf("%s: %w", c.formatType(under), errNone))
		return c.unknown
	}
	if !hasUnknown(under) {
		c.number(loc, under)
	}
	return typ
}

func (c *checker) this(loc ast.Node, this *sem.ThisExpr, typ super.Type) super.Type {
	for _, comp := range this.Chain {
		if comp.Nullish {
			typ = c.derefNullish(loc, typ, comp.ID, comp.Noneish)
		} else {
			typ = c.deref(loc, typ, comp.ID, comp.Noneish)
		}
	}
	return typ
}

// derefNullish is deref for a nullish field access (e.g., a SQL column
// reference), which produces null for a null value and in place of a missing
// field.
func (c *checker) derefNullish(loc ast.Node, typ super.Type, field string, noneish bool) super.Type {
	if isUnknown(typ) {
		return c.unknown
	}
	isNull := func(typ super.Type) bool {
		return super.TypeUnder(typ) == super.TypeNull
	}
	rest, ok := c.withoutTypes(defuse(typ), isNull)
	if !ok {
		return super.TypeNull
	}
	out := c.missingAsNull(c.deref(loc, rest, field, noneish))
	if rest != defuse(typ) {
		// The value may be null, in which case the field is null.
		out = c.fuse([]super.Type{out, super.TypeNull})
	}
	return out
}

// missingAsNone returns typ with any missing type replaced by a plain none.
func (c *checker) missingAsNone(typ super.Type) super.Type {
	under := defuse(typ)
	if hasUnknown(under) || !hasMissing(under) {
		return typ
	}
	rest, ok := c.withoutTypes(under, isMissingType)
	if !ok {
		return super.TypeNone
	}
	return c.orNone(rest)
}

// isStringKeyedMap reports whether typ is a map type with string keys.
func isStringKeyedMap(typ super.Type) bool {
	m, ok := coerce.Under(typ).(*super.TypeMap)
	return ok && coerce.Under(m.KeyType) == super.TypeString
}

func isRecordType(typ super.Type) bool {
	_, ok := coerce.Under(typ).(*super.TypeRecord)
	return ok
}

func isUnionType(typ super.Type) bool {
	_, ok := coerce.Under(typ).(*super.TypeUnion)
	return ok
}

// unionMembers returns types with each union in it, such as a named union,
// replaced by that union's members.
func unionMembers(types []super.Type) []super.Type {
	var out []super.Type
	for _, t := range types {
		if u, ok := coerce.Under(t).(*super.TypeUnion); ok {
			out = append(out, unionMembers(u.Types)...)
		} else {
			out = append(out, t)
		}
	}
	return out
}

// hasField reports whether typ is a record type with a field named field or
// is a type other than a record type, i.e., whether a field access on a value
// of type typ is something other than a record without the field.
func hasField(typ super.Type, field string) bool {
	rec, ok := coerce.Under(typ).(*super.TypeRecord)
	if !ok || hasUnknown(rec) {
		return true
	}
	_, ok = rec.IndexOfField(field)
	return ok
}

// missingAsNull returns typ with any missing type replaced by null.
func (c *checker) missingAsNull(typ super.Type) super.Type {
	under := defuse(typ)
	if hasUnknown(under) || !hasMissing(under) {
		return typ
	}
	rest, ok := c.withoutTypes(under, isMissingType)
	if !ok {
		return super.TypeNull
	}
	return c.fuse([]super.Type{rest, super.TypeNull})
}

func (c *checker) arrayElems(typ super.Type, elems []sem.ArrayElem) super.Type {
	fuser := c.newFuser()
	for _, elem := range elems {
		switch elem := elem.(type) {
		case *sem.SpreadElem:
			spreadType := c.expr(typ, elem.Expr)
			if arrayType, ok := spreadType.(*super.TypeArray); ok {
				spreadType = arrayType.Type
			} else {
				spreadType = c.unknown
			}
			fuser.fuse(spreadType)
		case *sem.ExprElem:
			// A none element is dropped from the array at runtime so it
			// doesn't contribute to the element type.
			if elemType := c.expr(typ, elem.Expr); !isNoneType(elemType) {
				fuser.fuse(elemType)
			}
		default:
			panic(elem)
		}
	}
	return defuse(fuser.Type())
}

func (c *checker) recordElems(typ super.Type, elems []sem.RecordElem) super.Type {
	var types []super.Type
	for _, elem := range elems {
		switch elem := elem.(type) {
		case *sem.SpreadElem:
			elemType := c.expr(typ, elem.Expr)
			if hasUnknown(elemType) {
				// If we're spreading an unknown type into this record, we don't
				// know the result at all.  Return unknown for the whole thing.
				return c.unknown
			}
			types = append(types, elemType)
		case *sem.FieldElem:
			types = append(types, c.expr(typ, elem.Value))
		default:
			panic(elem)
		}
	}
	return c.formRecordElems(elems, types)
}

// maxSpreadAlternatives limits the number of combinations of union members
// that formRecordElems considers for spreads of unions.
const maxSpreadAlternatives = 64

func (c *checker) formRecordElems(elems []sem.RecordElem, types []super.Type) super.Type {
	// The value spread from a union is one of its members, so the record
	// is one of the records formed from each combination of the members
	// of the spread unions.
	alts := [][]super.Type{nil}
	for k, elem := range elems {
		if _, ok := elem.(*sem.SpreadElem); !ok {
			continue
		}
		union, ok := coerce.Under(types[k]).(*super.TypeUnion)
		if !ok {
			continue
		}
		if len(alts)*len(union.Types) > maxSpreadAlternatives {
			return c.unknown
		}
		var next [][]super.Type
		for _, alt := range alts {
			for _, t := range union.Types {
				next = append(next, append(slices.Clone(alt), t))
			}
		}
		alts = next
	}
	if len(alts[0]) == 0 {
		return c.formRecord(elems, types)
	}
	var out []super.Type
	for _, alt := range alts {
		altTypes := slices.Clone(types)
		var i int
		for k, elem := range elems {
			if _, ok := elem.(*sem.SpreadElem); !ok {
				continue
			}
			if _, ok := coerce.Under(types[k]).(*super.TypeUnion); ok {
				altTypes[k] = alt[i]
				i++
			}
		}
		out = append(out, c.formRecord(elems, altTypes))
	}
	return c.fuse(out)
}

func (c *checker) formRecord(elems []sem.RecordElem, types []super.Type) super.Type {
	var fields []super.Field
	order := make(map[string]int)
	for k, elem := range elems {
		typ := types[k]
		switch elem := elem.(type) {
		case *sem.SpreadElem:
			if hasUnknown(typ) {
				// If we're spreading an unknown type into this record, we don't
				// know the result at all.  Return unknown for the whole thing.
				return c.unknown
			}
			if isStringKeyedMap(typ) {
				// A map's keys are spread as fields but they aren't
				// known statically.
				return c.unknown
			}
			// A value that isn't a record contributes no fields.
			recType, ok := coerce.Under(typ).(*super.TypeRecord)
			if !ok {
				continue
			}
			for _, f := range recType.Fields {
				if k, ok := order[f.Name]; ok {
					fields[k] = f
				} else {
					order[f.Name] = len(fields)
					fields = append(fields, f)
				}
			}
		case *sem.FieldElem:
			if isNoneType(typ) {
				// A field whose value is none is deleted from the record at
				// runtime, including a field of the same name from a spread.
				if k, ok := order[elem.Name]; ok {
					fields = slices.Delete(fields, k, k+1)
					delete(order, elem.Name)
					for name, j := range order {
						if j > k {
							order[name] = j - 1
						}
					}
				}
				continue
			}
			// A field whose value may be none may be absent.
			typ = c.noneAsMissing(typ)
			if k, ok := order[elem.Name]; ok {
				// As in the runtime, a field of the same name as an earlier
				// field (e.g., from a spread) replaces it in place.
				fields[k] = super.NewField(elem.Name, typ)
			} else {
				order[elem.Name] = len(fields)
				fields = append(fields, super.NewField(elem.Name, typ))
			}
		default:
			panic(elem)
		}
	}
	return c.t.sctx.MustLookupTypeRecord(fields)
}

// noneAsMissing returns typ with plain none replaced by missing if typ is a
// union (or the super value of a union) with plain none as a member, i.e., the type
// of a field whose value may be none, which disappears from a record, so the
// field may be missing.  A named type is a value and is returned as is.
func (c *checker) noneAsMissing(typ super.Type) super.Type {
	if typ == nil || hasUnknown(typ) {
		return typ
	}
	u, ok := defuse(typ).(*super.TypeUnion)
	if !ok || !slices.Contains(u.Types, super.Type(super.TypeNone)) {
		return typ
	}
	var types []super.Type
	for _, t := range u.Types {
		if t == super.TypeNone {
			t = super.TypeMissing
		}
		types = append(types, t)
	}
	out := c.unionOf(super.Flatten(types))
	if _, isSuper := typ.(*super.TypeSuper); isSuper {
		if _, isUnion := out.(*super.TypeUnion); isUnion {
			return c.t.sctx.MustLookupTypeSuper(out)
		}
	}
	return out
}

// unionOf returns the single type in types or else the union of types.
func (c *checker) unionOf(types []super.Type) super.Type {
	if len(types) == 1 {
		return types[0]
	}
	return c.union(types)
}

// formatType formats typ for an error message without its super types, which
// describe how values were combined rather than what they can be, so they
// don't help a query writer understand a type error.  (super(all), the any
// type, is kept.)
func (c *checker) formatType(typ super.Type) string {
	return sup.FormatType(c.stripSuper(c.stripNarrowed(typ)))
}

// stripNarrowed returns typ for use in an error message, i.e., without the
// names made up by narrowNamed.  A narrowed union is shown as the member types
// that are left since they say more than its name.
func (c *checker) stripNarrowed(typ super.Type) super.Type {
	return c.rewrite(typ, func(typ super.Type) super.Type {
		if named, ok := typ.(*super.TypeNamed); ok {
			if orig, ok := c.narrowed[named]; ok {
				if c.isUnion(named) {
					return c.stripNarrowed(named.Type)
				}
				return orig
			}
		}
		return nil
	})
}

func (c *checker) stripSuper(typ super.Type) super.Type {
	return c.rewrite(typ, func(typ super.Type) super.Type {
		if s, ok := typ.(*super.TypeSuper); ok && s.Type != super.TypeAll {
			return c.stripSuper(s.Type)
		}
		return nil
	})
}

// rewrite returns typ with each type in it, from the outside in, replaced by
// the result of replace unless it's nil.
func (c *checker) rewrite(typ super.Type, replace func(super.Type) super.Type) super.Type {
	if out := replace(typ); out != nil {
		return out
	}
	switch typ := typ.(type) {
	case *super.TypeRecord:
		fields := slices.Clone(typ.Fields)
		for i := range fields {
			fields[i].Type = c.rewrite(fields[i].Type, replace)
		}
		if out, err := c.t.sctx.LookupTypeRecord(fields); err == nil {
			return out
		}
	case *super.TypeArray:
		return c.t.sctx.LookupTypeArray(c.rewrite(typ.Type, replace))
	case *super.TypeSet:
		return c.t.sctx.LookupTypeSet(c.rewrite(typ.Type, replace))
	case *super.TypeMap:
		return c.t.sctx.LookupTypeMap(c.rewrite(typ.KeyType, replace), c.rewrite(typ.ValType, replace))
	case *super.TypeOption:
		return c.t.sctx.LookupTypeOption(c.rewrite(typ.Type, replace))
	case *super.TypeError:
		return c.t.sctx.LookupTypeError(c.rewrite(typ.Type, replace))
	case *super.TypeSuper:
		if typ.Type != super.TypeAll {
			return c.t.sctx.MustLookupTypeSuper(c.rewrite(typ.Type, replace))
		}
	case *super.TypeUnion:
		var types []super.Type
		for _, t := range typ.Types {
			types = append(types, c.rewrite(t, replace))
		}
		// A member that was a super value of a union is now a union, whose
		// types are members of the union.
		types = super.Flatten(types)
		if len(types) == 1 {
			return types[0]
		}
		if out, ok := c.t.sctx.LookupTypeUnion(types); ok {
			return out
		}
	}
	// Named types and the rest are kept.
	return typ
}

func (c *checker) union(types []super.Type) super.Type {
	if slices.ContainsFunc(types, isUnknown) {
		return c.unknown
	}
	return c.t.sctx.MustLookupTypeUnion(types)
}

func (c *checker) array(typ super.Type) super.Type {
	if isUnknown(typ) {
		return typ
	}
	return c.t.sctx.LookupTypeArray(typ)
}

func (c *checker) callBuiltin(call *sem.CallExpr, args []super.Type) super.Type {
	args = c.funcArgs(call.Tag, call.Args, args)
	if call.Tag == "cast" && len(call.Args) == 2 {
		return c.castType(args[0], call.Args[1])
	}
	if call.Tag == "some" && len(args) == 1 {
		return c.someType(args[0])
	}
	// XXX This will be handled in a subsequent PR where we add type signatures
	// to the package containing the built-in function implementatons.
	return c.unknown
}

// someType returns the type of some(x) for x of type typ.  Like the runtime,
// some passes an option, an error, or missing through unchanged.
func (c *checker) someType(typ super.Type) super.Type {
	if hasUnknown(typ) || c.hasSuper.Check(typ) {
		return c.unknown
	}
	switch coerce.Under(typ).(type) {
	case *super.TypeOption, *super.TypeError, *super.TypeOfMissing:
		return typ
	case *super.TypeOfNone:
		// some(none) is an error.
		return c.unknown
	}
	return c.t.sctx.LookupTypeOption(typ)
}

// castType returns the type of a cast of a value of type in to the type value
// e, which is known when e is a type expression (e.g., <int64> or a named
// type) and is otherwise unknown.  A cast passes a null through (except to
// an option type that doesn't admit null, which makes it the option's none)
// so the type admits null if in does, and a cast produces missing only from
// missing so the type admits missing only if in does.
func (c *checker) castType(in super.Type, e sem.Expr) super.Type {
	typeExpr, ok := e.(*sem.TypeExpr)
	if !ok {
		return c.unknown
	}
	typ, err := c.t.defs.LookupType(typeExpr.ID)
	if err != nil {
		return c.unknown
	}
	typ, err = c.t.sctx.TranslateType(typ)
	if err != nil {
		return c.unknown
	}
	if hasMissing(typ) && !hasUnknown(in) && !hasMissing(in) {
		rest, ok := c.withoutTypes(typ, isMissingType)
		if !ok {
			return c.unknown
		}
		typ = rest
	}
	out := typ
	if hasNone(in) {
		if super.TypeUnder(typ) == super.TypeMissing {
			// A cast of none to missing is an error.
			return c.unknown
		}
		none := castNoneType(c.t.sctx, typ)
		if isNoneType(in) {
			return none
		}
		out = c.fuse([]super.Type{typ, none})
	}
	if hasNullType(in) && !hasNullType(typ) {
		if o, ok := coerce.Under(typ).(*super.TypeOption); ok && !hasNullType(o.Type) {
			// A cast of null to an option type that doesn't admit null
			// is the option's none.
			return out
		}
		return c.fuse([]super.Type{out, super.TypeNull})
	}
	return out
}

// castNoneType returns the type of a cast of a plain none to typ.  Casting
// none to a type other than none, an option, or a union with a none member is
// shorthand for casting it to an option of that type.
func castNoneType(sctx *super.Context, typ super.Type) super.Type {
	switch t := super.TypeUnder(typ).(type) {
	case *super.TypeOption:
		return typ
	case *super.TypeUnion:
		if slices.Contains(t.Types, super.Type(super.TypeNone)) {
			return typ
		}
	}
	if super.TypeUnder(typ) == super.TypeNone {
		return typ
	}
	return sctx.LookupTypeOption(typ)
}

// hasNullType reports whether typ is null or a union with null as one of its
// types.
func hasNullType(typ super.Type) bool {
	if u, ok := coerce.Under(typ).(*super.TypeUnion); ok {
		return slices.ContainsFunc(u.Types, hasNullType)
	}
	return coerce.Under(typ) == super.TypeNull
}

func (c *checker) callFunc(call *sem.CallExpr, args []super.Type) super.Type {
	f, ok := c.t.resolver.funcs[call.Tag]
	if !ok {
		return c.unknown
	}
	if len(args) != len(f.params) {
		// The translator has already checked that len(args) is len(params)
		// but when there's an error, mismatches can still show up here so
		// we ignore these here.
		return c.unknown
	}
	fields := make([]super.Field, 0, len(args))
	for k, param := range f.params {
		fields = append(fields, super.Field{Name: param, Type: args[k]})
	}
	argsType := c.t.sctx.MustLookupTypeRecord(fields)
	if typ, ok := c.checked[argsType]; ok {
		return typ
	}
	// For recursive calls, we use unknown for the base type to halt the recursion
	// then fill the actual type computed from the unknown base type.  This has the
	// downside that we now have an error unknown in the sum type of the return value
	// of all recursive functions.  When we add (optional) type signatures to functions,
	// this problem will (partially) go away.
	c.checked[argsType] = c.unknown
	typ := c.expr(argsType, f.body)
	c.checked[argsType] = typ
	return typ
}

type pathType struct {
	elems []string
	typ   super.Type
}

func (c *checker) pathsToType(paths []pathType) super.Type {
	return c.putPaths(c.t.sctx.MustLookupTypeRecord(nil), paths)
}

func (c *checker) dropPaths(typ super.Type, drops []path) super.Type {
	for _, drop := range drops {
		typ = c.dropPath(typ, drop)
	}
	return typ
}

func (c *checker) dropPath(typ super.Type, drop path) super.Type {
	if len(drop.elems) == 0 {
		return nil
	}
	// Drop is a little tricky since it passes through non-record values so
	// we need to preserve any union type presented to its input. pickRec returns
	// a copy of the types slice so we can modify it.
	types, pick := pickRec(typ)
	if types == nil {
		// drop passes through non-records
		return typ
	}
	rec := coerce.Under(types[pick]).(*super.TypeRecord)
	off, ok := rec.IndexOfField(drop.elems[0])
	if !ok {
		if !hasUnknown(typ) {
			c.error(drop.loc, fmt.Errorf("no such field %q", drop.elems[0]))
		}
		return c.unknown
	}
	fields := slices.Clone(rec.Fields)
	childType := c.dropPath(fields[off].Type, path{drop.loc, drop.elems[1:]})
	if childType == nil {
		fields = slices.Delete(fields, off, off+1)
	} else {
		fields[off].Type = childType
	}
	types[pick] = c.t.sctx.MustLookupTypeRecord(fields)
	if len(types) > 1 {
		return c.union(super.Flatten(types))
	}
	return types[0]
}

func pickRec(typ super.Type) ([]super.Type, int) {
	switch typ := deoption(coerce.Under(typ)).(type) {
	case *super.TypeRecord:
		return []super.Type{typ}, 0
	case *super.TypeUnion:
		types := slices.Clone(typ.Types)
		for k := range types {
			if _, ok := coerce.Under(types[k]).(*super.TypeRecord); ok {
				return types, k
			}
		}
	}
	return nil, 0
}

func deoption(typ super.Type) super.Type {
	if typ, ok := coerce.Under(typ).(*super.TypeOption); ok {
		return typ.Type
	}
	return typ
}

func (c *checker) putPaths(inType super.Type, puts []pathType) super.Type {
	if isStringKeyedMap(inType) {
		return c.putMap(coerce.Under(inType).(*super.TypeMap), puts)
	}
	// Fuse each path as a single-record path into the input type.
	//fuser.fuse(typ)
	recType, ok := coerce.Under(inType).(*super.TypeRecord)
	if !ok {
		return c.unknown
	}
	for _, put := range puts {
		// A field whose value is a plain none disappears from the record
		// (e.g., an aggregate's group key), so it may be missing.
		leaf := c.noneAsMissing(put.typ)
		if isNoneType(leaf) {
			leaf = super.TypeMissing
		}
		typ := c.putInto(recType, put.elems, leaf)
		var ok bool
		recType, ok = typ.(*super.TypeRecord)
		if !ok {
			return c.unknown
		}
	}
	return recType
}

// putMap returns the type of the result of putting puts into a map of type
// typ, whose fields are put as keys (and whose paths into a key's value are
// put into the value as the runtime does), or unknown for a path into a value
// since the type of a key's value isn't known.
func (c *checker) putMap(typ *super.TypeMap, puts []pathType) super.Type {
	types := []super.Type{typ.ValType}
	for _, put := range puts {
		if len(put.elems) != 1 {
			return c.unknown
		}
		// A key whose value is none (or missing, its type as a leaf of
		// putPaths) is deleted from the map at runtime.
		typ := defuse(put.typ)
		if rest, ok := c.withoutTypes(typ, func(t super.Type) bool { return isNoneType(t) || isMissingType(t) }); ok {
			types = append(types, rest)
		}
	}
	return c.t.sctx.LookupTypeMap(typ.KeyType, c.fuse(types))
}

func (c *checker) putInto(recType *super.TypeRecord, path []string, leaf super.Type) super.Type {
	if len(path) == 0 {
		return leaf
	}
	if recType != nil {
		fields := slices.Clone(recType.Fields)
		if index, ok := recType.IndexOfField(path[0]); ok {
			// Put into an existing record field so its other fields are
			// kept, as the runtime does.  A field that isn't a record is
			// replaced by a record holding the rest of the path, but the
			// fields of a field of unknown type aren't known, so putting
			// into it leaves it unknown.
			switch typ := fields[index].Type; {
			case len(path) > 1 && hasUnknown(typ):
				fields[index].Type = c.unknown
			case len(path) > 1 && isStringKeyedMap(typ):
				// The rest of the path is put into the map as keys.
				m := coerce.Under(typ).(*super.TypeMap)
				fields[index].Type = c.putMap(m, []pathType{{elems: path[1:], typ: leaf}})
			default:
				inner, _ := coerce.Under(defuse(typ)).(*super.TypeRecord)
				fields[index].Type = c.putInto(inner, path[1:], leaf)
			}
		} else {
			fields = append(fields, super.NewField(path[0], c.putInto(nil, path[1:], leaf)))
		}
		return c.t.sctx.MustLookupTypeRecord(fields)
	}
	return c.t.sctx.MustLookupTypeRecord([]super.Field{super.NewField(path[0], c.putInto(nil, path[1:], leaf))})
}

type path struct {
	loc   ast.Node
	elems []string
}

func (c *checker) lvalsToPaths(exprs []sem.Expr) []path {
	var paths []path
	for _, e := range exprs {
		this, ok := e.(*sem.ThisExpr)
		if !ok {
			return nil
		}
		paths = append(paths, path{loc: this.Node, elems: this.Chain.Path()})
	}
	return paths
}

func (c *checker) fuse(types []super.Type) super.Type {
	if len(types) == 0 {
		return c.unknown
	}
	if len(types) == 1 {
		return types[0]
	}
	fuser := c.newFuser()
	for _, typ := range types {
		fuser.fuse(typ)
	}
	return c.mergeNarrowed(defuse(fuser.Type()))
}

func (c *checker) boolean(loc ast.Node, typ super.Type) bool {
	if hasOption(typ) {
		c.error(loc, fmt.Errorf("%s: %w", c.formatType(typ), errOption))
		return false
	}
	ok := typeCheck(typ, func(typ super.Type) bool {
		typ = coerce.Under(typ)
		return typ == super.TypeBool || typ == super.TypeNull
	})
	if !ok {
		c.error(loc, fmt.Errorf("boolean type required, encountered type %q", c.formatType(typ)))
	}
	return ok
}

func typeCheck(typ super.Type, check func(super.Type) bool) bool {
	if isUnknown(typ) {
		return true
	}
	if u, ok := coerce.Under(typ).(*super.TypeUnion); ok {
		for _, t := range u.Types {
			if typeCheck(t, check) {
				return true
			}
		}
		return false
	}
	if o, ok := coerce.Under(typ).(*super.TypeOption); ok {
		return typeCheck(o.Type, check)
	}
	return check(typ)
}

func (c *checker) integer(loc ast.Node, typ super.Type) bool {
	ok := typeCheck(typ, func(typ super.Type) bool {
		return super.IsInteger(typ.ID())
	})
	if !ok {
		c.error(loc, fmt.Errorf("integer type required, encountered %s", c.formatType(typ)))
	}
	return ok
}

// number checks that typ is numeric for an arithmetic operator.  Unlike most
// checks, it requires that every type of a union be numeric (or null or an
// error, which arithmetic passes through) since arithmetic on a value of any
// other type is an error, e.g., x+1 where x is int64|string.  A union like
// this can be narrowed, e.g., x.(int64)??0.
func (c *checker) number(loc ast.Node, typ super.Type) bool {
	ok := isNumber(typ)
	if !ok {
		c.error(loc, fmt.Errorf("numeric type required, encountered %s", c.formatType(typ)))
	}
	return ok
}

// isNumber reports whether typ is numeric or null or, for a union, whether
// each of its types is numeric, null, or an error and at least one isn't an
// error.
func isNumber(typ super.Type) bool {
	if isUnknown(typ) {
		return true
	}
	switch typ := coerce.Under(typ).(type) {
	case *super.TypeUnion:
		var ok bool
		for _, t := range typ.Types {
			if isErrorType(t) {
				continue
			}
			if !isNumber(t) {
				return false
			}
			ok = true
		}
		return ok
	case *super.TypeOption:
		return isNumber(typ.Type)
	}
	id := coerce.Under(typ).ID()
	return super.IsNumber(id) || id == super.IDNull
}

// e ?. f => if e is none, then none otherwise e.f
// so typeof(e?.f) is option(typeof(e.f))
// but only if e is an option type, otherwise the type is error|typeof(e.f)
// errNoSuchField is wrapped by the error for a field access that can never
// succeed, i.e., where no type of the value has the field.  It isn't wrapped
// by the error for a field access on a union where only some of the types
// have the field, which is what ok() handles (see checkOk).
var errNoSuchField = errors.New("no such field")

func (c *checker) deref(loc ast.Node, inType super.Type, field string, noneish bool) super.Type {
	if isUnknown(inType) {
		return c.unknown
	}
	switch typ := coerce.Under(inType).(type) {
	case *super.TypeMap:
		t, _ := c.indexMap(loc, typ, super.TypeString)
		return t
	case *super.TypeRecord:
		which, ok := typ.IndexOfField(field)
		if !ok {
			if !hasUnknown(typ) {
				c.error(loc, fmt.Errorf("%w %q", errNoSuchField, field))
			}
			return c.unknown
		}
		fieldType := typ.Fields[which].Type
		if noneish {
			// e?.f is a plain none when field f may be missing from e.
			return c.missingAsNone(fieldType)
		}
		return fieldType
	case *super.TypeUnion:
		union := typ
		if slices.ContainsFunc(typ.Types, isUnionType) {
			// Check a union in this one, such as a named union, by its members.
			typ = c.t.sctx.MustLookupTypeUnion(super.UniqueTypes(unionMembers(typ.Types)))
		}
		if hasNone(typ) {
			// The value may be a bare none (e.g., it's from ok()), which
			// has no type to carry, so e?.f is a bare none when e is and
			// e.f doesn't handle none.
			if !noneish {
				c.error(loc, fmt.Errorf("%s: %w", c.formatType(union), errNone))
				return c.unknown
			}
			rest, ok := c.withoutTypes(typ, isNoneType)
			if !ok {
				return super.TypeNone
			}
			return c.orNone(c.deref(loc, rest, field, noneish))
		}
		// A field access on a union type checks only if it type checks for every
		// type in the union, so the query handles every case (e.g., with
		// ok(), which turns the errors into none).  The result is the fused
		// type of the field in the types where it checks, which is what's
		// left for ok() when there are errors.  A filter, a case of a switch,
		// or a case or conditional expression can remove types from the
		// union first, e.g., where kind(x) == "record" (see narrow).
		var types, failed []super.Type
		// found is true if a type has the field, i.e., other than null and
		// missing, whose fields are null and missing.
		var found bool
		// none is true if e?.f is a plain none for a record type in the
		// union without field f.
		var none bool
		// A map with string keys may have any key, which can't be checked,
		// so when the union has one (e.g., the data was a record and is now
		// a map), a record type without the field isn't an error either.
		stringMap := slices.ContainsFunc(typ.Types, isStringKeyedMap)
		for _, t := range typ.Types {
			if t == super.TypeNull {
				types = append(types, t)
				continue
			}
			if noneish && !hasField(t, field) {
				none = true
				continue
			}
			if stringMap && isRecordType(t) && !hasField(t, field) {
				continue
			}
			c.pushErrs()
			fieldType := c.deref(loc, t, field, noneish)
			if len(c.popErrs()) == 0 {
				types = append(types, fieldType)
				if t != super.TypeMissing {
					found = true
				}
			} else {
				failed = append(failed, t)
			}
		}
		if len(types) == 0 || none && !found {
			// No type has the field, so ?. doesn't apply.
			c.error(loc, fmt.Errorf("%w %q: . applied to %s", errNoSuchField, field, c.formatType(inType)))
			return c.unknown
		}
		if len(failed) > 0 {
			err := fmt.Errorf("no such field %q: . applied to %s in %s", field, c.formatType(c.unionOf(failed)), c.formatType(inType))
			if !found {
				// No type has the field.
				err = fmt.Errorf("%w %q: . applied to %s in %s", errNoSuchField, field, c.formatType(c.unionOf(failed)), c.formatType(inType))
			}
			c.error(loc, err)
		}
		out := c.fuse(types)
		if none {
			out = c.orNone(out)
		}
		return out
	case *super.TypeOption:
		// e?.f is a plain none when e is none and otherwise e.f, so its
		// type is typeof(e.f)|none, whereas e.f on an option doesn't handle
		// none.  The plain none disappears from a record expression (e.g.,
		// {y:e?.f} has no field y when e is none), an array, or a map.
		if !noneish {
			c.error(loc, fmt.Errorf("%s: %w", c.formatType(inType), errNone))
			return c.unknown
		}
		return c.orNone(c.deref(loc, typ.Type, field, noneish))
	case *super.TypeOfNone:
		if !noneish {
			c.error(loc, fmt.Errorf("%s: %w", c.formatType(inType), errNone))
			return c.unknown
		}
		return typ
	case *super.TypeOfType:
		// A field of a type value is a type value (or an error if the
		// type has no such field, which we can't know statically).
		return super.TypeType
	case *super.TypeOfMissing:
		// A field of a missing value is missing too, so leave the missing
		// in the type for whatever uses it to catch.
		return typ
	}
	c.error(loc, fmt.Errorf("%w %q: . applied to %s", errNoSuchField, field, c.formatType(inType)))
	return c.unknown

}

func (c *checker) logical(lloc, rloc ast.Node, lhs, rhs super.Type) {
	c.boolean(lloc, lhs)
	c.boolean(rloc, rhs)
}

// in checks the operands of the in operator, for which the runtime requires
// that the left-hand side be comparable with the right-hand side or some
// value nested in it (see coerce.Containable).  Otherwise the result is a
// runtime error so this must hold for every type of a union operand.
func (c *checker) in(loc, lloc, rloc ast.Node, lhs, rhs super.Type) {
	typ := c.uncontaining(lhs, rhs)
	if typ == nil {
		return
	}
	switch typ.(type) {
	case *super.TypeArray, *super.TypeSet, *super.TypeRecord, *super.TypeMap:
		loc = lloc
	case *super.TypeOfNet:
		loc = rloc
	}
	c.error(loc, errors.New(coerce.InMismatch(typ)))
}

// uncontaining returns the type in b (b itself or, for a union, one of its
// types) for which a value of type a isn't containable, or nil if there is
// none.
func (c *checker) uncontaining(a, b super.Type) super.Type {
	a, b = coerce.Under(a), coerce.Under(b)
	if isUnknown(a) || isUnknown(b) {
		return nil
	}
	if o, ok := a.(*super.TypeOption); ok {
		// An option is compared by its payload.
		return c.uncontaining(o.Type, b)
	}
	if u, ok := a.(*super.TypeUnion); ok {
		for _, t := range u.Types {
			if typ := c.uncontaining(t, b); typ != nil {
				return typ
			}
		}
		return nil
	}
	if u, ok := b.(*super.TypeUnion); ok {
		for _, t := range u.Types {
			if typ := c.uncontaining(a, t); typ != nil {
				return typ
			}
		}
		return nil
	}
	if passesComparison(a) || passesComparison(b) || coerce.Containable(c.t.sctx, c.hasSuper.Check, c.widen(a), c.widen(b)) {
		return nil
	}
	return b
}

// passesComparison reports whether a comparison or in with a value of type
// typ is null or an error, which the runtime decides before it looks at the
// other type.
func passesComparison(typ super.Type) bool {
	switch typ.(type) {
	case *super.TypeOfNull, *super.TypeOfNone, *super.TypeOfMissing, *super.TypeError:
		return true
	}
	return false
}

// comparison checks the operands of a comparison operator, which the runtime
// compares only when coerce.ComparisonType has a type for them.  Otherwise the
// comparison is a runtime error so every type of a union operand must be
// comparable with every type of the other operand.  The compare function
// compares values of any types.  == and != compare an option with a value
// that isn't an option by its payload, while an ordering operator requires
// that both be options.
func (c *checker) comparison(op string, loc ast.Node, lhs, rhs super.Type) super.Type {
	lhs, rhs = defuse(lhs), defuse(rhs)
	equality := op == "==" || op == "!="
	// A null, an error, or missing is the result of a comparison with an
	// option, so only the other types of the operands matter here.
	passes := func(t super.Type) bool {
		t = coerce.Under(t)
		return t != super.TypeNone && passesComparison(t)
	}
	l, lok := c.withoutTypes(lhs, passes)
	r, rok := c.withoutTypes(rhs, passes)
	if lok && rok {
		if lo, ok := coerce.Under(l).(*super.TypeOption); ok {
			if ro, ok := coerce.Under(r).(*super.TypeOption); ok {
				// Options compare their payloads, and none equals
				// only none.
				lhs, rhs = lo.Type, ro.Type
				l, r = lhs, rhs
			}
		}
		// Otherwise, an option is ordered only against an option, which
		// a value of unknown type may be.
		for _, pair := range [][2]super.Type{{l, r}, {r, l}} {
			if !equality && hasOption(pair[0]) && !isUnknown(coerce.Under(pair[1])) {
				c.error(loc, fmt.Errorf("%s: %w", sup.FormatType(c.stripNarrowed(pair[0])), errOption))
				return super.TypeBool
			}
		}
	}
	if !c.compares(lhs, rhs, equality) {
		c.error(loc, errors.New(coerce.TypeMismatch(op, c.stripNarrowed(lhs), c.stripNarrowed(rhs))))
	}
	return super.TypeBool
}

// compares reports whether values of types a and b can be compared.  If
// payloads is true, an option (a or b or a type in a union) is compared by
// its payload, as == and != compare it with a value that isn't an option.
func (c *checker) compares(a, b super.Type, payloads bool) bool {
	a, b = coerce.Under(a), coerce.Under(b)
	if payloads {
		a, b = coerce.Under(deoption(a)), coerce.Under(deoption(b))
	}
	if isUnknown(a) || isUnknown(b) {
		return true
	}
	if u, ok := a.(*super.TypeUnion); ok {
		return !slices.ContainsFunc(u.Types, func(t super.Type) bool {
			return !c.compares(t, b, payloads)
		})
	}
	if u, ok := b.(*super.TypeUnion); ok {
		return !slices.ContainsFunc(u.Types, func(t super.Type) bool {
			return !c.compares(a, t, payloads)
		})
	}
	if passesComparison(a) || passesComparison(b) {
		return true
	}
	_, ok := coerce.ComparisonType(c.t.sctx, c.hasSuper.Check, c.widen(a), c.widen(b))
	return ok
}

// comparable reports whether some value of type a may equal some value of
// type b, as required by map indexing, which (unlike the comparison
// operators) is none for values of other types.
func comparable(a, b super.Type) bool {
	if isUnknown(a) || isUnknown(b) {
		return true
	}
	// An option's none equals a plain none.
	if a, ok := coerce.Under(a).(*super.TypeOption); ok {
		return hasNone(b) || comparable(a.Type, b)
	}
	if b, ok := coerce.Under(b).(*super.TypeOption); ok {
		return hasNone(a) || comparable(a, b.Type)
	}
	if u, ok := coerce.Under(a).(*super.TypeUnion); ok {
		for _, t := range u.Types {
			if comparable(t, b) {
				return true
			}
		}
		return false
	}
	if u, ok := coerce.Under(b).(*super.TypeUnion); ok {
		for _, t := range u.Types {
			if comparable(a, t) {
				return true
			}
		}
		return false
	}
	aid := coerce.Under(a).ID()
	bid := coerce.Under(b).ID()
	if aid == bid || aid == super.IDNull || bid == super.IDNull {
		return true
	}
	if super.IsNumber(aid) {
		return super.IsNumber(bid)
	}
	switch coerce.Under(a).(type) {
	case *super.TypeRecord:
		_, ok := coerce.Under(b).(*super.TypeRecord)
		return ok
	case *super.TypeArray:
		if _, ok := coerce.Under(b).(*super.TypeArray); ok {
			return ok
		}
		_, ok := coerce.Under(b).(*super.TypeSet)
		return ok
	case *super.TypeSet:
		if _, ok := coerce.Under(b).(*super.TypeArray); ok {
			return ok
		}
		_, ok := coerce.Under(b).(*super.TypeSet)
		return ok
	case *super.TypeMap:
		_, ok := coerce.Under(b).(*super.TypeMap)
		return ok
	}
	return false
}

func (c *checker) arithmetic(lloc, rloc ast.Node, lhs, rhs super.Type) super.Type {
	if hasUnknown(lhs) || hasUnknown(rhs) {
		return c.unknown
	}
	c.number(lloc, lhs)
	c.number(rloc, rhs)
	return c.fuse([]super.Type{lhs, rhs})
}

func (c *checker) minus(lloc, rloc ast.Node, lhs, rhs super.Type) super.Type {
	typ := c.arithmetic(lloc, rloc, lhs, rhs)
	// The difference of two timestamps is a duration.
	if isTimestamp(lhs) && isTimestamp(rhs) {
		if hasNullType(typ) {
			return c.fuse([]super.Type{super.TypeDuration, super.TypeNull})
		}
		return super.TypeDuration
	}
	return typ
}

// isTimestamp reports whether typ is timestamp or a union of timestamp types
// and null (e.g., a nullable column or a mix of named and unnamed timestamps).
func isTimestamp(typ super.Type) bool {
	u, ok := coerce.Under(typ).(*super.TypeUnion)
	if !ok {
		return coerce.Under(typ).ID() == super.IDTimestamp
	}
	var found bool
	for _, t := range u.Types {
		switch {
		case isTimestamp(t):
			found = true
		case coerce.Under(t) != super.TypeNull:
			return false
		}
	}
	return found
}

func (c *checker) plus(loc ast.Node, lhs, rhs super.Type) super.Type {
	if hasUnknown(lhs) || hasUnknown(rhs) {
		return c.unknown
	}
	if isNumber(lhs) && isNumber(rhs) {
		return c.fuse([]super.Type{lhs, rhs})
	}
	c.error(loc, fmt.Errorf("type mismatch: %s + %s", c.formatType(lhs), c.formatType(rhs)))
	return c.unknown
}

func hasString(typ super.Type) bool {
	if isUnknown(typ) {
		return true
	}
	switch typ := coerce.Under(typ).(type) {
	case *super.TypeOfString, *super.TypeOfNull:
		return true
	case *super.TypeUnion:
		return slices.ContainsFunc(typ.Types, hasString)
	}
	return false
}

// isUnknown reports whether typ is the checker's unknown type, which is
// any (or super(all), the data model's type for a value of any type, whose
// supertype is any).
func isUnknown(typ super.Type) bool {
	return coerce.IsUnknown(typ)
}

func hasUnknown(typ super.Type) bool {
	if u, ok := coerce.Under(typ).(*super.TypeUnion); ok {
		if slices.ContainsFunc(u.Types, hasUnknown) {
			return true
		}
	}
	if o, ok := coerce.Under(typ).(*super.TypeOption); ok {
		return hasUnknown(o.Type)
	}
	return isUnknown(typ)
}

func hasMissing(typ super.Type) bool {
	if u, ok := coerce.Under(typ).(*super.TypeUnion); ok {
		if slices.ContainsFunc(u.Types, hasMissing) {
			return true
		}
	}
	return coerce.Under(typ) == super.TypeMissing
}

// mayBeMissing reports whether typ is a union with missing as one of its
// types, as for a field that's absent from some records.
func mayBeMissing(typ super.Type) bool {
	u, ok := coerce.Under(typ).(*super.TypeUnion)
	return ok && slices.ContainsFunc(u.Types, hasMissing)
}

// hasNone reports whether typ is none or a union with none as one of its
// types.
func hasNone(typ super.Type) bool {
	if u, ok := coerce.Under(typ).(*super.TypeUnion); ok {
		return slices.ContainsFunc(u.Types, hasNone)
	}
	return coerce.Under(typ) == super.TypeNone
}

func hasOption(typ super.Type) bool {
	if u, ok := coerce.Under(typ).(*super.TypeUnion); ok {
		if slices.ContainsFunc(u.Types, hasOption) {
			return true
		}
	}
	_, ok := coerce.Under(typ).(*super.TypeOption)
	return ok
}

// listTypes returns the array and set types that a value of type typ may
// have, or the unknown type if typ is unknown.
func (c *checker) listTypes(typ super.Type) []super.Type {
	if isUnknown(typ) {
		return []super.Type{c.unknown}
	}
	switch typ := coerce.Under(typ).(type) {
	case *super.TypeArray, *super.TypeSet:
		return []super.Type{typ}
	case *super.TypeUnion:
		var types []super.Type
		for _, t := range typ.Types {
			types = append(types, c.listTypes(t)...)
		}
		return types
	case *super.TypeOption:
		return c.listTypes(typ.Type)
	}
	return nil
}

// mapElemType returns the type of the elements that map() passes to its
// function for a value of type typ.  It returns false if typ can't be an
// array or set.
func (c *checker) mapElemType(typ super.Type) (super.Type, bool) {
	listTypes := c.listTypes(typ)
	if len(listTypes) == 0 {
		return nil, false
	}
	var types []super.Type
	for _, listType := range listTypes {
		elemType := super.InnerType(listType)
		if elemType == nil {
			return c.unknown, true
		}
		types = append(types, defuse(elemType))
	}
	return c.fuse(types), true
}

// mapResultType returns the type of map() over a value of type typ whose
// function returns elemType: an array or set of elemType, as typ is, or
// unknown if typ may be either.
func (c *checker) mapResultType(typ, elemType super.Type) super.Type {
	var isArray, isSet bool
	for _, listType := range c.listTypes(typ) {
		switch listType.(type) {
		case *super.TypeArray:
			isArray = true
		case *super.TypeSet:
			isSet = true
		default:
			return c.unknown
		}
	}
	switch {
	case isArray && isSet:
		return c.unknown
	case isArray:
		return c.t.sctx.LookupTypeArray(elemType)
	case isSet:
		return c.t.sctx.LookupTypeSet(elemType)
	}
	return c.unknown
}

func (c *checker) indexOf(cloc, iloc ast.Node, container, index super.Type) (super.Type, bool) {
	if hasUnknown(container) {
		return c.unknown, true
	}
	switch typ := coerce.Under(container).(type) {
	case *super.TypeArray:
		c.pushErrs()
		c.integer(iloc, index)
		if errs := c.popErrs(); len(errs) > 0 {
			c.keepErrs(errs)
			return typ.Type, false
		}
		return typ.Type, true
	case *super.TypeSet:
		c.pushErrs()
		c.integer(iloc, index)
		if errs := c.popErrs(); len(errs) > 0 {
			c.keepErrs(errs)
			return typ.Type, false
		}
		return typ.Type, true
	case *super.TypeRecord:
		ok := typeCheck(index, func(typ super.Type) bool {
			id := coerce.Under(typ).ID()
			return id == super.IDString || super.IsInteger(id) || id == super.IDNull
		})
		if !ok {
			c.error(iloc, errors.New("string or integer type required to index record"))
		}
		var types []super.Type
		for _, field := range typ.Fields {
			types = append(types, field.Type)
		}
		return c.fuse(types), true
	case *super.TypeMap:
		if !comparable(typ.KeyType, index) {
			c.error(iloc, errors.New("type mismatch indexing map"))
			return typ.ValType, false
		}
		return typ.ValType, true
	case *super.TypeUnion:
		c.pushErrs()
		var types []super.Type
		var valid bool
		for _, t := range typ.Types {
			typ, ok := c.indexOf(cloc, iloc, t, index)
			if ok {
				types = append(types, typ)
				valid = true
			}
		}
		errs := c.popErrs()
		if !valid {
			c.keepErrs(errs)
		}
		return c.fuse(types), valid
	case *super.TypeOption:
		return c.indexOf(cloc, iloc, typ.Type, index)
	case *super.TypeOfType:
		// A type value indexed by a field name or position is a type value
		// (or an error if the type has no such field, which we can't know
		// statically).
		ok := typeCheck(index, func(typ super.Type) bool {
			id := coerce.Under(typ).ID()
			return id == super.IDString || super.IsInteger(id)
		})
		if !ok {
			c.error(iloc, errors.New("string or integer type required to index type value"))
			return c.unknown, false
		}
		return super.TypeType, true
	default:
		c.error(cloc, fmt.Errorf("indexed entity is not indexable"))
		return c.unknown, false
	}
}

func (c *checker) indexMap(loc ast.Node, m *super.TypeMap, index super.Type) (super.Type, bool) {
	if isUnknown(index) {
		return c.unknown, true
	}
	if !c.coerceable(index, m.KeyType) {
		c.error(loc, errors.New("type mismatch between map key and index"))
		return c.unknown, false
	}
	return m.ValType, true
}

func (c *checker) sliceable(loc ast.Node, typ super.Type) {
	if hasUnknown(typ) {
		return
	}
	switch coerce.Under(typ).(type) {
	case *super.TypeArray, *super.TypeSet, *super.TypeRecord, *super.TypeOfString, *super.TypeOfBytes:
	default:
		c.error(loc, fmt.Errorf("sliced entity is not sliceable"))
	}
}

func (c *checker) coerceable(from, to super.Type) bool {
	if isUnknown(from) || isUnknown(to) {
		return true
	}
	if u, ok := coerce.Under(from).(*super.TypeUnion); ok {
		for _, t := range u.Types {
			if c.coerceable(t, to) {
				return true
			}
		}
		return false
	}
	if u, ok := coerce.Under(to).(*super.TypeUnion); ok {
		for _, t := range u.Types {
			if c.coerceable(from, t) {
				return true
			}
		}
		return false
	}
	fromID := coerce.Under(from).ID()
	toID := coerce.Under(to).ID()
	if fromID == toID || fromID == super.IDNull || toID == super.IDNull {
		return true
	}
	if super.IsNumber(toID) {
		return super.IsNumber(fromID)
	}
	switch coerce.Under(to).(type) {
	case *super.TypeRecord:
		_, ok := coerce.Under(from).(*super.TypeRecord)
		return ok
	case *super.TypeArray:
		if _, ok := coerce.Under(from).(*super.TypeArray); ok {
			return ok
		}
		_, ok := coerce.Under(from).(*super.TypeSet)
		return ok
	case *super.TypeSet:
		if _, ok := coerce.Under(from).(*super.TypeArray); ok {
			return ok
		}
		_, ok := coerce.Under(from).(*super.TypeSet)
		return ok
	case *super.TypeMap:
		_, ok := coerce.Under(from).(*super.TypeMap)
		return ok
	}
	return false
}

func (c *checker) pushErrs() {
	c.estack = append(c.estack, nil)
}

func (c *checker) popErrs() errlist {
	n := len(c.estack) - 1
	errs := c.estack[n]
	c.estack = c.estack[:n]
	return errs
}

func (c *checker) keepErrs(errs errlist) {
	n := len(c.estack) - 1
	c.estack[n] = append(c.estack[n], errs...)
}

func (c *checker) error(loc ast.Node, err error) {
	c.estack[len(c.estack)-1].error(loc, err)
}

func (c *checker) newFuser() *fuser {
	return &fuser{super.NewFuser(c.t.sctx), c.unknown}
}

type fuser struct {
	fuser   *super.Fuser
	unknown super.Type
}

func (f *fuser) fuse(typ super.Type) {
	f.fuser.Fuse(typ)
}

func (f *fuser) Type() super.Type {
	typ := f.fuser.SuperType()
	if typ == nil {
		return f.unknown
	}
	return typ
}

func (c *checker) aggFunc(name string, arg ast.Node, argType super.Type, filter ast.Node, filterType super.Type) super.Type {
	// An aggregate function skips none values but a field that may be
	// absent must be converted to none with ok(), e.g., count(y.ok()).
	if arg != nil {
		c.notMissing(arg, argType)
	}
	if filter == nil || c.notMissing(filter, filterType) {
		c.boolean(filter, filterType)
	}
	//XXX TBD... need to type check args and get return value
	return c.unknown
}

// groupKey checks the type of a grouping expression.  A missing value
// can't be a group key so a field that may be absent must be converted
// to none with ok(), e.g., aggregate count() by y.ok(), in which case
// the values where the field is absent form the none group.
func (c *checker) groupKey(loc ast.Node, typ super.Type) {
	c.notMissing(loc, typ)
}

// unwrapOptions returns the type of the values of type typ with their options
// unwrapped, as for group keys, which are grouped as == compares them: an
// option's some is its payload and its none is a plain none (see
// expr.UnwrapOptions).
func (c *checker) unwrapOptions(typ super.Type) super.Type {
	if hasUnknown(typ) || !hasOption(defuse(typ)) {
		return typ
	}
	var types []super.Type
	under := coerce.Under(defuse(typ))
	if u, ok := under.(*super.TypeUnion); ok {
		types = u.Types
	} else {
		types = []super.Type{under}
	}
	var out []super.Type
	for _, t := range types {
		if o, ok := coerce.Under(t).(*super.TypeOption); ok {
			out = append(out, defuse(o.Type), super.TypeNone)
		} else {
			out = append(out, t)
		}
	}
	return c.t.sctx.MustLookupTypeSuper(c.t.sctx.MustLookupTypeUnion(super.Flatten(out)))
}

// mayBeNoneKey reports whether a group key whose expression has type typ may
// be a plain none, which leaves the key out of the aggregate's output record.
func (c *checker) mayBeNoneKey(typ super.Type) bool {
	return hasUnknown(typ) || hasNone(defuse(c.unwrapOptions(typ)))
}

// result reports an error at loc if typ, the type of a value the query
// produces (e.g., an output value, record field, array element, or assigned
// field), may be missing, as for a field that's absent from some records.
// Such a missing value is an error at runtime, so it must be converted to
// none with ok(), e.g., values y.ok().
func (c *checker) result(loc ast.Node, typ super.Type) {
	typ = defuse(typ)
	if typ != nil && !hasUnknown(typ) && mayBeMissing(typ) {
		c.error(loc, errMissing)
	}
}

// values returns the type of the output of a values operator whose
// expressions have types.  The operator drops plain nones, so none is removed
// from each type and an expression that's always a plain none produces no
// values.  (An option none or a none of a named type is a value and is kept.)
func (c *checker) values(types []super.Type) super.Type {
	var out []super.Type
	for _, typ := range types {
		if typ, ok := c.withoutPlainNone(typ); ok {
			out = append(out, typ)
		}
	}
	return c.fuse(out)
}

// withoutPlainNone returns typ with plain none removed from it (from its
// members if it's a union).  It returns false if nothing is left.
func (c *checker) withoutPlainNone(typ super.Type) (super.Type, bool) {
	if typ == nil || hasUnknown(typ) {
		return typ, true
	}
	if _, ok := defuse(typ).(*super.TypeNamed); ok {
		// A none of a named type (including a named union) is a value.
		return typ, true
	}
	sup, isSuper := typ.(*super.TypeSuper)
	out, ok := c.withoutTypes(defuse(typ), func(typ super.Type) bool {
		return typ == super.TypeNone
	})
	if !ok {
		return nil, false
	}
	if isSuper && out != sup.Type {
		if _, isUnion := out.(*super.TypeUnion); isUnion {
			// The values are still those of a super value.
			return c.t.sctx.MustLookupTypeSuper(out), true
		}
	}
	return out, true
}

// handlesMissing is the set of built-in functions whose purpose is to test or
// handle missing and error values, so their arguments may be missing.  ok()
// has its own check (see checker.ok), as does is_ok(), which the translator
// turns into a call of ok().
var handlesMissing = map[string]bool{
	// coalesce returns its first argument that isn't null, missing,
	// none, or an error.
	"coalesce": true,
	// has, has_error, is, and is_error test for a field or key, an
	// error, or a type, and grep and cidr_match search a value.  They
	// are predicates that are false for a missing value (except
	// is_error, which is true), like a comparison, whose operands may
	// also be missing.
	"cidr_match": true,
	"grep":       true,
	"has":        true,
	"has_error":  true,
	"is":         true,
	"is_error":   true,
	// kind and typeof describe any value, including a missing one.
	"kind":   true,
	"typeof": true,
}

// funcArgs reports an error for each argument of a call to the built-in
// function tag whose type, in types, may be missing, as for the operand of
// an operator, unless the function handles missing values.  (The arguments
// of a user-defined function aren't checked here since its body is checked
// with their types.)  It returns types with missing removed from the types
// of the arguments it reported.
func (c *checker) funcArgs(tag string, args []sem.Expr, types []super.Type) []super.Type {
	if handlesMissing[tag] {
		return types
	}
	var out []super.Type
	for k, arg := range args {
		if k >= len(types) {
			break
		}
		if _, ok := arg.(*sem.FuncRef); ok {
			continue
		}
		if c.notMissing(arg, types[k]) {
			continue
		}
		if typ, ok := c.withoutTypes(defuse(types[k]), isMissingType); ok {
			if out == nil {
				out = slices.Clone(types)
			}
			out[k] = typ
		}
	}
	if out == nil {
		return types
	}
	return out
}

// notMissing reports an error at loc if typ may be missing.
func (c *checker) notMissing(loc ast.Node, typ super.Type) bool {
	typ = defuse(typ)
	if typ == nil || hasUnknown(typ) || !hasMissing(typ) {
		return true
	}
	c.error(loc, errMissing)
	return false
}

// typeAssert returns the type of a type assertion of a value of type in to
// the type of the type expression e, which is the asserted type (or, for a
// named union type, the named type or one of its members) or none,
// plus any error or missing types of in, which a type assertion passes
// through (unless the asserted type is the error type).
func (c *checker) typeAssert(in super.Type, e sem.Expr) super.Type {
	target := c.typeOfTypeExpr(e)
	if target == nil {
		return c.unknown
	}
	types := []super.Type{target}
	if _, ok := target.(*super.TypeNamed); ok {
		if u, ok := coerce.Under(target).(*super.TypeUnion); ok {
			// A value whose type is a member of a named union type is
			// the value with its member type (not the named type).
			types = append(types, u.Types...)
		}
	}
	if !hasUnknown(in) {
		members := []super.Type{defuse(in)}
		if u, ok := coerce.Under(members[0]).(*super.TypeUnion); ok {
			members = u.Types
		}
		for _, t := range members {
			if (isErrorType(t) || isMissingType(t)) && t != target {
				types = append(types, t)
			}
		}
	}
	return c.orNone(c.fuse(types))
}

// typeOfTypeExpr returns the type of the type expression e or nil if it
// isn't known.
func (c *checker) typeOfTypeExpr(e sem.Expr) super.Type {
	typeExpr, ok := e.(*sem.TypeExpr)
	if !ok {
		return nil
	}
	typ, err := c.t.defs.LookupType(typeExpr.ID)
	if err != nil {
		return nil
	}
	if typ, err = c.t.sctx.TranslateType(typ); err != nil {
		return nil
	}
	return typ
}

// caseInputType returns the type of input, the input of a case of a match
// expression (see translator.matchExpr) evaluated on a value of type typ,
// where the assertion of the matched value has the case's type since the
// case matched.
func (c *checker) caseInputType(typ super.Type, input sem.Expr) super.Type {
	switch e := input.(type) {
	case *sem.TypeAssertExpr:
		if target := c.typeOfTypeExpr(e.Type); target != nil {
			return target
		}
		return c.unknown
	case *sem.RecordExpr:
		// The first field is the asserted matched value and the others
		// are the with values.
		var fields []super.Field
		for k, elem := range e.Elems {
			f, ok := elem.(*sem.FieldElem)
			if !ok {
				return c.unknown
			}
			ftyp := c.expr(typ, f.Value)
			if k == 0 {
				ftyp = c.caseInputType(typ, f.Value)
			}
			fields = append(fields, super.NewField(f.Name, ftyp))
		}
		if rec, err := c.t.sctx.LookupTypeRecord(fields); err == nil {
			return rec
		}
		return c.unknown
	}
	return c.expr(typ, input)
}

// matchType returns the type of a match expression whose matched value has
// type in, whose cases have types targets (nil if unknown), and whose case
// (and else) expressions have types types.  An error or missing value that
// no case matches is passed through, and without an else, the value is
// none if no case matches, unless the cases cover every type of in.
func (c *checker) matchType(in super.Type, targets, types []super.Type, hasElse bool) super.Type {
	out := slices.Clone(types)
	exhaustive := !hasUnknown(in) && !slices.Contains(targets, nil)
	members := []super.Type{defuse(in)}
	if u, ok := coerce.Under(members[0]).(*super.TypeUnion); ok {
		members = u.Types
	}
	for _, m := range members {
		matched := slices.ContainsFunc(targets, func(target super.Type) bool {
			return target != nil && slices.ContainsFunc(c.layers(m), func(t super.Type) bool {
				return matchesType(t, target)
			})
		})
		if matched {
			continue
		}
		if isErrorType(m) || isMissingType(m) {
			out = append(out, m)
			continue
		}
		exhaustive = false
	}
	if hasElse || exhaustive {
		return c.fuse(out)
	}
	return c.orNone(c.fuse(out))
}

// matchesType returns true if every value of type typ has type target in a
// type assertion, i.e., typ is target or a member of the union type target.
// (An option whose some value has type target doesn't match since its none
// doesn't.)
func matchesType(typ, target super.Type) bool {
	if typ == target {
		return true
	}
	if u, ok := super.TypeUnder(target).(*super.TypeUnion); ok {
		return slices.Contains(u.Types, typ)
	}
	return false
}
