package expr

import (
	"bytes"
	"cmp"

	"github.com/superdb/super"
	"github.com/superdb/super/order"
	"github.com/superdb/super/pkg/field"
	samexpr "github.com/superdb/super/runtime/sam/expr"
	"github.com/superdb/super/runtime/sam/expr/coerce"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/vector"
)

// SortExpr is a sort key: an expression and the order and position of nulls
// by which its values are sorted.
type SortExpr struct {
	Evaluator
	Order order.Which
	Nulls order.Nulls
}

func NewSortExpr(eval Evaluator, o order.Which, n order.Nulls) SortExpr {
	return SortExpr{eval, o, n}
}

// GuessSortExpr returns the sort expression of a sort or top with no sort
// expressions, whose key is guessed from typ, the type of the first value it
// receives.  The key is evaluated as the same field given as a sort
// expression would be.  It sorts in descending order if reverse is true and
// otherwise in ascending order, with nulls last.
func GuessSortExpr(sctx *super.Context, typ super.Type, reverse bool) SortExpr {
	o := order.Asc
	if reverse {
		o = order.Desc
	}
	return NewSortExpr(NewDottedExpr(sctx, guessSortKey(typ).Chain()), o, order.NullsLast)
}

// guessSortKey returns the first integer field of typ or, if there is none,
// its first float field, its first field that isn't a timestamp, or ts.  It
// returns this if typ isn't a record type.
func guessSortKey(typ super.Type) field.Path {
	recType := super.TypeRecordOf(typ)
	if recType == nil {
		// A nil field.Path is equivalent to "this".
		return nil
	}
	if f := firstMatchingField(recType, super.IsInteger); f != nil {
		return f
	}
	if f := firstMatchingField(recType, super.IsFloat); f != nil {
		return f
	}
	isNotTime := func(id int) bool { return id != super.IDTimestamp }
	if f := firstMatchingField(recType, isNotTime); f != nil {
		return f
	}
	return field.Path{"ts"}
}

func firstMatchingField(typ *super.TypeRecord, pred func(id int) bool) field.Path {
	for _, f := range typ.Fields {
		if pred(f.Type.ID()) {
			return field.Path{f.Name}
		}
		if typ := super.TypeRecordOf(f.Type); typ != nil {
			if ff := firstMatchingField(typ, pred); ff != nil {
				return append(field.Path{f.Name}, ff...)
			}
		}
	}
	return nil
}

// NewMissingIfError returns an evaluator for e that evaluates to missing
// where e is an error, e.g., for a field that isn't there.  A table's sort
// keys are evaluated this way, as the row-based DottedExpr with which tables
// were previously written did, so values without a key sort and appear in
// object key ranges as missing (i.e., null).  An error value of the key is
// likewise treated as missing.
func NewMissingIfError(e Evaluator) Evaluator {
	return &missingIfError{e}
}

type missingIfError struct {
	eval Evaluator
}

func (m *missingIfError) Eval(vec vector.Any) vector.Any {
	return vector.Apply(vector.ApplyRipUnions, func(vecs ...vector.Any) vector.Any {
		if _, ok := vector.Under(vecs[0]).(*vector.Error); ok {
			return vector.NewMissing(vecs[0].Len())
		}
		return vecs[0]
	}, m.eval.Eval(vec))
}

// nullsMax reports whether s treats null as the maximum value.
func (s *SortExpr) nullsMax() bool {
	return s.Order == order.Asc && s.Nulls == order.NullsLast ||
		s.Order == order.Desc && s.Nulls == order.NullsFirst
}

// Comparator compares the rows of vectors by a list of sort keys.  It orders
// values as samexpr.Comparator does but evaluates the sort keys a vector at
// a time and compares the common types natively, so it reads only the sort
// keys of each row.
type Comparator struct {
	exprs []SortExpr
}

func NewComparator(exprs ...SortExpr) *Comparator {
	return &Comparator{exprs}
}

// SortKeys holds the sort keys of the rows of a vector.
type SortKeys struct {
	vecs []vector.Any
	cols []*sortCol
}

// Eval evaluates the sort keys of the rows of vec.
func (c *Comparator) Eval(vec vector.Any) *SortKeys {
	keys := &SortKeys{}
	for _, e := range c.exprs {
		key := e.Eval(vec)
		keys.vecs = append(keys.vecs, key)
		keys.cols = append(keys.cols, newSortCol(key))
	}
	return keys
}

// Compare compares row i of a with row j of b, returning a negative number if
// the row of a comes first, a positive number if the row of b comes first,
// and zero if their sort keys are equal.
func (c *Comparator) Compare(a *SortKeys, i uint32, b *SortKeys, j uint32) int {
	for k := range c.exprs {
		e := &c.exprs[k]
		pa, ia := a.cols[k].lookup(i)
		pb, ib := b.cols[k].lookup(j)
		if e.Order == order.Desc {
			pa, ia, pb, ib = pb, ib, pa, ia
		}
		if v := compareParts(pa, ia, pb, ib, e.nullsMax()); v != 0 {
			return v
		}
	}
	return 0
}

// Value returns the value of the kth sort key of row i.
func (s *SortKeys) Value(k int, i uint32) super.Value {
	return vector.ValueAt(scode.NewBuilder(), s.vecs[k], i)
}

// A sortCol holds the values of a sort key for the rows of a vector as parts
// of a single type each, so lookup maps a row to its part and slot.
type sortCol struct {
	parts   []*sortPart
	tags    []uint32 // Nil if all rows are in parts[0]
	forward []uint32 // Slot in parts[tags[i]] of row i
}

func newSortCol(vec vector.Any) *sortCol {
	// Rip unions and supers so each part has a single, concrete type.  The
	// result is a Dynamic whose values are flat or a single flat vector.
	vec = vector.Apply(vector.ApplyRipUnions|vector.ApplyRipSupers, func(vecs ...vector.Any) vector.Any {
		return vecs[0]
	}, vec)
	if d, ok := vec.(*vector.Dynamic); ok {
		col := &sortCol{tags: d.Tags, forward: d.ForwardTagMap()}
		for _, vec := range d.Values {
			var p *sortPart
			if vec != nil {
				p = newSortPart(vec)
			}
			col.parts = append(col.parts, p)
		}
		return col
	}
	return &sortCol{parts: []*sortPart{newSortPart(vec)}}
}

func (c *sortCol) lookup(i uint32) (*sortPart, uint32) {
	if c.tags == nil {
		return c.parts[0], i
	}
	return c.parts[c.tags[i]], c.forward[i]
}

type sortClass int

const (
	classNull sortClass = iota
	classInt
	classUint
	classFloat
	classBool
	classBytes
	classString
	classOther
)

// A sortPart holds the values of a vector of a single type in the form in
// which they're compared.
type sortPart struct {
	vec    vector.Any
	typ    super.Type // Underlying type of vec
	id     int
	class  sortClass
	ints   []int64
	uints  []uint64
	floats []float64
	bools  []bool
	bytes  [][]byte
	strs   []string
}

func newSortPart(vec vector.Any) *sortPart {
	vec = vector.Under(vec)
	typ := super.TypeUnder(vec.Type())
	p := &sortPart{vec: vec, typ: typ, id: typ.ID()}
	n := vec.Len()
	switch id := p.id; {
	case id == super.IDNull:
		p.class = classNull
	case super.IsFloat(id):
		p.class = classFloat
		p.floats = make([]float64, n)
		for i := range n {
			p.floats[i] = vector.FloatValue(vec, i)
		}
	case super.IsSigned(id) && id != super.IDInt128:
		p.class = classInt
		p.ints = make([]int64, n)
		for i := range n {
			p.ints[i] = vector.IntValue(vec, i)
		}
	case super.IsUnsigned(id) && id != super.IDUint128:
		p.class = classUint
		p.uints = make([]uint64, n)
		for i := range n {
			p.uints[i] = vector.UintValue(vec, i)
		}
	case id == super.IDBool:
		p.class = classBool
		p.bools = make([]bool, n)
		for i := range n {
			p.bools[i] = vector.BoolValue(vec, i)
		}
	case id == super.IDBytes:
		p.class = classBytes
		p.bytes = make([][]byte, n)
		for i := range n {
			p.bytes[i] = vector.BytesValue(vec, i)
		}
	case id == super.IDString:
		p.class = classString
		p.strs = make([]string, n)
		for i := range n {
			p.strs[i] = vector.StringValue(vec, i)
		}
	default:
		p.class = classOther
	}
	return p
}

// value returns the value at slot as a super.Value of the part's underlying
// type.
func (p *sortPart) value(slot uint32) super.Value {
	val := vector.ValueAt(scode.NewBuilder(), p.vec, slot)
	return super.NewValue(p.typ, val.Bytes())
}

func (p *sortPart) isNumber() bool {
	return p.class == classInt || p.class == classUint || p.class == classFloat
}

func (p *sortPart) float(slot uint32) float64 {
	switch p.class {
	case classInt:
		return float64(p.ints[slot])
	case classUint:
		return float64(p.uints[slot])
	}
	return p.floats[slot]
}

// compareParts compares the value at slot i of a with the value at slot j of
// b as samexpr.Comparator compares values.
func compareParts(a *sortPart, i uint32, b *sortPart, j uint32, nullsMax bool) int {
	nullA, nullB := a.class == classNull, b.class == classNull
	switch {
	case nullA && nullB:
		return 0
	case nullA:
		if nullsMax {
			return 1
		}
		return -1
	case nullB:
		if nullsMax {
			return -1
		}
		return 1
	}
	if a.isNumber() && b.isNumber() {
		return compareNumbers(a, i, b, j)
	}
	if a.id != b.id && (!super.IsNumber(a.id) || !super.IsNumber(b.id)) {
		return super.CompareTypes(a.typ, b.typ)
	}
	switch a.class {
	case classBool:
		if av, bv := a.bools[i], b.bools[j]; av == bv {
			return 0
		} else if av {
			return 1
		}
		return -1
	case classBytes:
		return bytes.Compare(a.bytes[i], b.bytes[j])
	case classString:
		return cmp.Compare(a.strs[i], b.strs[j])
	}
	// Other types, and 128-bit integers compared with other numbers, are
	// uncommon as sort keys so compare them as values.
	return samexpr.CompareValues(a.value(i), b.value(j), nullsMax)
}

// compareNumbers compares numbers of any types as samexpr.Comparator does.
func compareNumbers(a *sortPart, i uint32, b *sortPart, j uint32) int {
	switch {
	case a.class == classFloat || b.class == classFloat:
		return coerce.CompareFloats(a.float(i), b.float(j))
	case a.class == classInt && b.class == classInt:
		return cmp.Compare(a.ints[i], b.ints[j])
	case a.class == classInt:
		if av := a.ints[i]; av < 0 {
			return -1
		} else {
			return cmp.Compare(uint64(av), b.uints[j])
		}
	case b.class == classInt:
		if bv := b.ints[j]; bv < 0 {
			return 1
		} else {
			return cmp.Compare(a.uints[i], uint64(bv))
		}
	}
	return cmp.Compare(a.uints[i], b.uints[j])
}
