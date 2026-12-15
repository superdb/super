package expr

import (
	"slices"
	"sync"

	"github.com/RoaringBitmap/roaring/v2"
	"github.com/superdb/super"
	"github.com/superdb/super/runtime/sam/expr/coerce"
	samfunc "github.com/superdb/super/runtime/sam/expr/function"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/bitvec"
	"github.com/superdb/super/vector/vbuild"
	"github.com/superdb/super/vector/vhash"
)

type Not struct {
	sctx *super.Context
	expr Evaluator
}

var _ Evaluator = (*Not)(nil)

func NewLogicalNot(sctx *super.Context, e Evaluator) *Not {
	return &Not{sctx, e}
}

func (n *Not) Eval(val vector.Any) vector.Any {
	return evalBool(n.sctx, n.eval, n.expr.Eval(val))
}

func (n *Not) eval(vecs ...vector.Any) vector.Any {
	if vec, ok := CatchFirst(n.sctx, CatchAll, vecs, "'not' operator"); ok {
		return vec
	}
	switch vec := vecs[0].(type) {
	case *vector.Bool:
		return vector.Not(vec)
	case *vector.Const:
		v := !vector.BoolValue(vec, 0)
		return vector.NewConstBool(v, vec.Len())
	default:
		panic(vec)
	}
}

type And struct {
	sctx *super.Context
	lhs  Evaluator
	rhs  Evaluator
}

func NewLogicalAnd(sctx *super.Context, lhs, rhs Evaluator) *And {
	return &And{sctx, lhs, rhs}
}

func (a *And) Eval(val vector.Any) vector.Any {
	return evalBool(a.sctx, a.eval, a.lhs.Eval(val), a.rhs.Eval(val))
}

func (a *And) eval(vecs ...vector.Any) vector.Any {
	lhs, rhs := vecs[0], vecs[1]
	lhsKind, rhsKind := lhs.Kind(), rhs.Kind()
	switch {
	case lhsKind == vector.KindNull:
		if rhsKind == vector.KindNull {
			return lhs
		}
		if rhsKind == vector.KindError {
			return rhs
		}
		return a.evalWithNullOrError(rhs, lhs)
	case rhsKind == vector.KindNull:
		if lhsKind == vector.KindError {
			return lhs
		}
		return a.evalWithNullOrError(lhs, rhs)
	case lhsKind == vector.KindError:
		if rhsKind == vector.KindError {
			return lhs
		}
		return a.evalWithNullOrError(rhs, lhs)
	case rhsKind == vector.KindError:
		return a.evalWithNullOrError(lhs, rhs)
	}
	blhs, brhs := FlattenBool(lhs), FlattenBool(rhs)
	return vector.NewBool(bitvec.And(blhs.Bits, brhs.Bits))
}

func (*And) evalWithNullOrError(boolVec, nullOrErrorVec vector.Any) vector.Any {
	// true and nullOrError = nullOrError
	// false and any = false
	var index []uint32
	for i := range boolVec.Len() {
		if vector.BoolValue(boolVec, i) {
			index = append(index, i)
		}
	}
	return combine(boolVec, nullOrErrorVec, index)
}

func combine(baseVec, overlayVec vector.Any, index []uint32) vector.Any {
	if len(index) == 0 {
		return baseVec
	}
	if len(index) == int(overlayVec.Len()) {
		return overlayVec
	}
	baseVec = vector.ReversePick(baseVec, index)
	overlayVec = vector.Pick(overlayVec, index)
	return vector.Combine(baseVec, index, overlayVec)
}

func EvalOr(sctx *super.Context, lhs, rhs vector.Any) vector.Any {
	return evalBool(sctx, (*Or)(nil).eval, lhs, rhs)
}

type Or struct {
	sctx *super.Context
	lhs  Evaluator
	rhs  Evaluator
}

func NewLogicalOr(sctx *super.Context, lhs, rhs Evaluator) *Or {
	return &Or{sctx, lhs, rhs}
}

func (o *Or) Eval(val vector.Any) vector.Any {
	return evalBool(o.sctx, o.eval, o.lhs.Eval(val), o.rhs.Eval(val))
}

func (o *Or) eval(vecs ...vector.Any) vector.Any {
	lhs, rhs := vecs[0], vecs[1]
	switch lhsKind, rhsKind := lhs.Kind(), rhs.Kind(); {
	case lhsKind == vector.KindNull:
		if rhsKind == vector.KindNull || rhsKind == vector.KindError {
			return lhs
		}
		return o.evalWithNullOrError(rhs, lhs)
	case rhsKind == vector.KindNull:
		if lhsKind == vector.KindError {
			return rhs
		}
		return o.evalWithNullOrError(lhs, rhs)
	case lhsKind == vector.KindError:
		if rhsKind == vector.KindError {
			return lhs
		}
		return o.evalWithNullOrError(rhs, lhs)
	case rhsKind == vector.KindError:
		return o.evalWithNullOrError(lhs, rhs)
	}
	return vector.Or(FlattenBool(lhs), FlattenBool(rhs))
}

func (*Or) evalWithNullOrError(boolVec, nullOrErrorVec vector.Any) vector.Any {
	// false or nullOrError = nullOrError
	// true or any = true
	var index []uint32
	for i := range boolVec.Len() {
		if !vector.BoolValue(boolVec, i) {
			index = append(index, i)
		}
	}
	return combine(boolVec, nullOrErrorVec, index)
}

// evalBool evaluates e using val to computs a boolean result.  For elements
// of the result that are not boolean, an error is calculated for each non-bool
// slot and they are returned as an error.  If all of the value slots are errors,
// then the return value is nil.
func evalBool(sctx *super.Context, fn func(...vector.Any) vector.Any, vecs ...vector.Any) vector.Any {
	return vector.Apply(vector.ApplyRipUnions|vector.ApplyRipSupers, func(vecs ...vector.Any) vector.Any {
		for i, vec := range vecs {
			vec := vector.Under(vec)
			if k := vec.Kind(); k == vector.KindBool || k == vector.KindNull || k == vector.KindError {
				vecs[i] = vec
			} else {
				vecs[i] = vector.NewWrappedError(sctx, "not type bool", vec)
			}
		}
		return fn(vecs...)
	}, vecs...)
}

func FlattenBool(vec vector.Any) *vector.Bool {
	switch vec := vec.(type) {
	case *vector.Const:
		if vector.BoolValue(vec, 0) {
			return vector.NewTrue(vec.Len())
		}
		return vector.NewFalse(vec.Len())
	case *vector.Dynamic:
		out := vector.NewFalse(vec.Len())
		for i := range vec.Len() {
			if vec.Values[vec.Tags[i]].Kind() == vector.KindBool && vector.BoolValue(vec, i) {
				out.Set(i)
			}
		}
		return out
	case *vector.Bool:
		return vec
	case *vector.Null:
		return vector.NewFalse(vec.Len())
	default:
		panic(vector.Format(vec))
	}
}

type In struct {
	sctx     *super.Context
	lhs      Evaluator
	rhs      Evaluator
	defuse   *SuperDefuse
	pw       *PredicateWalk
	hasSuper samfunc.SuperChecker
	// containable caches coerce.Containable for pairs of operand types.
	containable map[[2]super.Type]bool
}

func NewIn(sctx *super.Context, lhs, rhs Evaluator) *In {
	return &In{sctx: sctx, lhs: lhs, rhs: rhs, defuse: NewSuperDefuse(sctx), pw: NewPredicateWalk(sctx, NewLenientCompare(sctx, "==").eval)}
}

func (i *In) Eval(this vector.Any) vector.Any {
	lhs := i.defuse.Eval(i.lhs.Eval(this))
	rhs := i.defuse.Eval(i.rhs.Eval(this))
	return vector.Apply(vector.ApplyRipUnions, i.eval, lhs, rhs)
}

func (i *In) eval(vecs ...vector.Any) vector.Any {
	if vecs[0].Kind() == vector.KindOption {
		// An option is compared by its payload as == compares it, so a
		// some is in a value holding its payload and an option none is
		// in one holding a none.
		lhs := vector.UnderOption(vecs[0]).Any
		return vector.Apply(vector.ApplyRipUnions, i.evalPayload, lhs, vecs[1])
	}
	if vec, ok := CatchFirst(i.sctx, CatchAll, vecs, "'in' operator"); ok {
		return vec
	}
	return i.evalCaught(vecs[0], vecs[1])
}

// evalPayload is eval for the payload of an option, which is a none (but
// not an unhandled one) for an option none.
func (i *In) evalPayload(vecs ...vector.Any) vector.Any {
	if vecs[0].Kind() != vector.KindNone {
		return i.eval(vecs...)
	}
	if vec, ok := CatchFirst(i.sctx, CatchAll, vecs[1:], "'in' operator"); ok {
		return vec
	}
	return i.evalCaught(vecs[0], vecs[1])
}

func (i *In) evalCaught(lhs, rhs vector.Any) vector.Any {
	if rtyp := rhs.Type(); !i.isContainable(lhs.Type(), rtyp) {
		return vector.NewStringError(i.sctx, coerce.InMismatch(rtyp), lhs.Len())
	}
	return i.pw.Eval(lhs, rhs)
}

func (i *In) isContainable(a, b super.Type) bool {
	key := [2]super.Type{a, b}
	ok, cached := i.containable[key]
	if !cached {
		ok = coerce.Containable(i.sctx, i.hasSuper.Check, a, b)
		if i.containable == nil {
			i.containable = make(map[[2]super.Type]bool)
		}
		i.containable[key] = ok
	}
	return ok
}

type PredicateWalk struct {
	sctx *super.Context
	pred func(...vector.Any) vector.Any

	// sets caches the hash sets of constant lists (see constListSet).
	mu   sync.Mutex
	sets map[listKey]*listEntry
}

func NewPredicateWalk(sctx *super.Context, pred func(...vector.Any) vector.Any) *PredicateWalk {
	return &PredicateWalk{sctx: sctx, pred: pred}
}

func (p *PredicateWalk) Eval(vecs ...vector.Any) vector.Any {
	return vector.Apply(vector.ApplyRipUnions, p.eval, vecs...)
}

func (p *PredicateWalk) eval(vecs ...vector.Any) vector.Any {
	lhs, rhs := vecs[0], vecs[1]
	if rhs.Kind() == vector.KindOption {
		// The payload of a nested option is searched.
		return p.Eval(lhs, vector.UnderOption(rhs).Any)
	}
	out := p.pred(lhs, rhs)
	rhs = vector.Under(rhs)
	var index []uint32
	if view, ok := rhs.(*vector.View); ok {
		rhs = view.Any
		index = view.Index
	}
	switch rhs := rhs.(type) {
	case *vector.Const:
		switch list := rhs.Any.(type) {
		case *vector.Array:
			if set := p.constListSet(list.Values, list.Offsets, nil, lhs.Len()); set != nil {
				if vec, ok := set.contains(lhs); ok {
					return EvalOr(p.sctx, out, vec)
				}
			}
		case *vector.Set:
			if set := p.constListSet(list.Values, list.Offsets, nil, lhs.Len()); set != nil {
				if vec, ok := set.contains(lhs); ok {
					return EvalOr(p.sctx, out, vec)
				}
			}
		}
		return p.evalRHSConst(out, lhs, rhs.Any)
	case *vector.Record:
		for _, vec := range rhs.Fields {
			if index != nil {
				vec = vector.Pick(vec, index)
			}
			out = EvalOr(p.sctx, out, p.Eval(lhs, vec))
		}
		return out
	case *vector.Array:
		if set := p.constListSet(rhs.Values, rhs.Offsets, index, lhs.Len()); set != nil {
			if vec, ok := set.contains(lhs); ok {
				return EvalOr(p.sctx, out, vec)
			}
		}
		return EvalOr(p.sctx, out, p.evalForList(lhs, rhs.Values, rhs.Offsets, index))
	case *vector.Set:
		if set := p.constListSet(rhs.Values, rhs.Offsets, index, lhs.Len()); set != nil {
			if vec, ok := set.contains(lhs); ok {
				return EvalOr(p.sctx, out, vec)
			}
		}
		return EvalOr(p.sctx, out, p.evalForList(lhs, rhs.Values, rhs.Offsets, index))
	case *vector.Map:
		out = EvalOr(p.sctx, out, p.evalForList(lhs, rhs.Keys, rhs.Offsets, index))
		return EvalOr(p.sctx, out, p.evalForList(lhs, rhs.Values, rhs.Offsets, index))
	case *vector.Union:
		if index != nil {
			panic("vector.Union unexpected in vector.View")
		}
		return EvalOr(p.sctx, out, vector.Apply(vector.ApplyRipUnions, p.Eval, lhs, rhs))
	case *vector.Error:
		if index != nil {
			panic("vector.Error unexpected in vector.View")
		}
		return EvalOr(p.sctx, out, p.Eval(lhs, rhs.Vals))
	default:
		return out
	}
}

// listKey identifies the elements of a list in a list vector.
type listKey struct {
	values     vector.Any
	start, end uint32
}

// constListSet returns a hash set of the elements of a list if every one of
// the n rows of a list vector (with values, offsets, and an optional view
// index) is that list, as when the result of an uncorrelated subquery is
// picked for each row, and if the elements are suited to a hash set (see
// newHashSet).  Otherwise, it returns nil.  The set is computed once for
// each list and cached.  Since building a set costs more than searching the
// list once, a list searched for a single row is searched as usual the first
// time it's seen, as for a correlated subquery evaluated a row at a time,
// and a set is built only if it's seen again.
func (p *PredicateWalk) constListSet(values vector.Any, offsets, index []uint32, n uint32) *hashSet {
	if n == 0 {
		return nil
	}
	var slot uint32
	if index != nil {
		slot = index[0]
		for _, i := range index[:n] {
			if i != slot {
				return nil
			}
		}
	} else if len(offsets) != 2 {
		return nil
	}
	key := listKey{values, offsets[slot], offsets[slot+1]}
	p.mu.Lock()
	defer p.mu.Unlock()
	entry, ok := p.sets[key]
	if !ok {
		if p.sets == nil || len(p.sets) > 16 {
			p.sets = make(map[listKey]*listEntry)
		}
		entry = &listEntry{}
		p.sets[key] = entry
		if n == 1 {
			return nil
		}
	}
	if !entry.built {
		entry.set = newHashSet(values, key.start, key.end)
		entry.built = true
	}
	return entry.set
}

// listEntry is a cache entry for constListSet.  The set is nil if the list
// is unsuited to a hash set or if built is false.
type listEntry struct {
	set   *hashSet
	built bool
}

// hashSet is the set of the elements of a list whose elements all have one
// type whose values are equal (as == compares them) only if vhash.Table keys
// them as equal.  Its table is not safe for concurrent lookups, so mu
// guards them.
type hashSet struct {
	typ   super.Type
	mu    sync.Mutex
	table *vhash.Table
}

// newHashSet returns a hashSet of the elements of values from start to end or
// nil if they're unsuited to a hash set, i.e., if they're not all of one
// hashable type (see hashable).  An empty list isn't suited since its element
// type isn't known.
func newHashSet(values vector.Any, start, end uint32) *hashSet {
	if start == end {
		return nil
	}
	if _, ok := values.(*vector.Dynamic); ok {
		return nil
	}
	values = underVec(values)
	typ := values.Type()
	if !hashable(typ) {
		return nil
	}
	index := make([]uint32, end-start)
	for k := range index {
		index[k] = start + uint32(k)
	}
	table := vhash.NewTable([]super.Type{typ})
	table.FindOrInsert([]vector.Any{vector.Pick(values, index)})
	return &hashSet{typ: typ, table: table}
}

// underVec returns vec with any named or ref type removed, including from
// the value held by a vector.Const or vector.Dict, so its type is that of
// its values.
func underVec(vec vector.Any) vector.Any {
	vec = vector.Under(vec)
	switch v := vec.(type) {
	case *vector.Const:
		if under := vector.Under(v.Any); under != v.Any {
			return vector.NewConst(under, v.Len())
		}
	case *vector.Dict:
		if under := vector.Under(v.Any); under != v.Any {
			return vector.NewDict(under, v.Index, v.Counts)
		}
	}
	return vec
}

// hashable returns true if two values of type typ are equal (as == compares
// them) only if vhash.Table keys them as equal.  That's not so for floats
// (e.g., 0.0 == -0.0 but NaN != NaN), nulls, or IP addresses and networks
// (e.g., an IPv4 address equals its IPv4-mapped IPv6 address).
func hashable(typ super.Type) bool {
	switch typ.ID() {
	case super.IDUint8, super.IDUint16, super.IDUint32, super.IDUint64,
		super.IDInt8, super.IDInt16, super.IDInt32, super.IDInt64,
		super.IDDuration, super.IDTime, super.IDBool, super.IDBytes,
		super.IDString, super.IDType:
		return true
	}
	return false
}

// contains returns a bool vector telling whether each value of lhs is in s and
// true, or false if lhs's type isn't that of s's elements (e.g., for values
// that compare equal across types), in which case the caller searches the
// list as usual.
func (s *hashSet) contains(lhs vector.Any) (vector.Any, bool) {
	if super.TypeUnder(lhs.Type()) != s.typ {
		return nil, false
	}
	lhs = underVec(lhs)
	out := vector.NewFalse(lhs.Len())
	s.mu.Lock()
	defer s.mu.Unlock()
	for slot, id := range s.table.Find([]vector.Any{lhs}) {
		if id != vhash.Miss {
			out.Set(uint32(slot))
		}
	}
	return out, true
}

// evalRHSConst assumes rhs is the fresh, single-row vector held by a
// vector.Const (as built by vector.NewConstFromValue), so its elements are
// exactly the values of that row.
func (p *PredicateWalk) evalRHSConst(out, lhs, rhs vector.Any) vector.Any {
	n := lhs.Len()
	var elems []vector.Any
	switch rhs := rhs.(type) {
	case *vector.Array:
		elems = elemConsts(rhs.Values, n)
	case *vector.Set:
		elems = elemConsts(rhs.Values, n)
	case *vector.Map:
		elems = append(elemConsts(rhs.Keys, n), elemConsts(rhs.Values, n)...)
	case *vector.Record:
		for _, field := range rhs.Fields {
			elems = append(elems, elemConsts(field, n)...)
		}
	default:
		return out
	}
	for _, vec := range elems {
		out = EvalOr(p.sctx, out, p.Eval(lhs, vec))
	}
	return out
}

func elemConsts(vec vector.Any, n uint32) []vector.Any {
	out := make([]vector.Any, vec.Len())
	if dynamic, ok := vector.Deunion(vec).(*vector.Dynamic); ok {
		forward := dynamic.ForwardTagMap()
		for k := range dynamic.Len() {
			b := vbuild.New(dynamic.TypeOf(k))
			b.Write(vector.Pick(dynamic.Values[dynamic.Tags[k]], []uint32{forward[k]}))
			out[k] = vector.NewConst(b.Build(), n)
		}
	} else {
		for k := range vec.Len() {
			b := vbuild.New(vec.Type())
			b.Write(vector.Pick(vec, []uint32{k}))
			out[k] = vector.NewConst(b.Build(), n)
		}
	}
	return out
}

func (p *PredicateWalk) evalForList(lhs, rhs vector.Any, offsets, index []uint32) vector.Any {
	n := lhs.Len()
	var nulls, trues roaring.Bitmap
	var lhsIndex, rhsIndex []uint32
	for j := range n {
		idx := j
		if index != nil {
			idx = index[j]
		}
		start, end := offsets[idx], offsets[idx+1]
		if start == end {
			continue
		}
		n := end - start
		lhsIndex = slices.Grow(lhsIndex[:0], int(n))[:n]
		rhsIndex = slices.Grow(rhsIndex[:0], int(n))[:n]
		for k := range n {
			lhsIndex[k] = j
			rhsIndex[k] = k + start
		}
		lhsView := vector.Pick(lhs, lhsIndex)
		rhsView := vector.Pick(rhs, rhsIndex)
		vec := p.Eval(lhsView, rhsView)
		if hasTrue(vec) {
			trues.Add(j)
		} else if hasNull(vec) {
			nulls.Add(j)
		}
	}
	truesVec := vector.NewFalse(n)
	trues.WriteDenseTo(truesVec.GetBits())
	nullsVec := vector.NewNull(n)
	return combine(truesVec, nullsVec, nulls.ToArray())
}

func hasNull(vec vector.Any) bool {
	var hasNull bool
	vector.Apply(vector.ApplyRipUnions, func(vecs ...vector.Any) vector.Any {
		hasNull = hasNull || vecs[0].Kind() == vector.KindNull
		return vecs[0]
	}, vec)
	return hasNull
}

func hasTrue(vec vector.Any) bool {
	var hasTrue bool
	vector.Apply(vector.ApplyRipUnions, func(vecs ...vector.Any) vector.Any {
		vec := vecs[0]
		if !hasTrue && vec.Kind() == vector.KindBool {
			for i := range vec.Len() {
				if vector.BoolValue(vec, i) {
					hasTrue = true
					break
				}
			}
		}
		return vec
	}, vec)
	return hasTrue
}
