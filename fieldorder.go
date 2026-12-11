package super

// orderFields returns f.super with the fields of each record type ordered by
// rank aggregation over the field orders of the fused types.  For each
// record type of the supertype, the pairwise margin of fields x and y is the
// number of fused record types (at that position of the supertype) in which
// x precedes y minus the number in which y precedes x, and x beats y when
// the margin is positive.  Fields are ordered by repeatedly taking a field
// that no remaining field beats, preferring higher Copeland score (the
// number of fields a field beats minus the number it loses to), then higher
// net margin (the sum of its margins), then name (see fieldVotes.rank).  This
// preserves the field orders of the fused types when they agree and is
// independent of the order in which the types were fused.
//
// Votes are keyed by the supertype's record type rather than by its
// position(s) in the supertype since a record type has a single field order
// wherever it appears.
func (f *Fuser) orderFields() Type {
	o := &fieldOrderer{
		sctx:  f.sctx,
		votes: make(map[*TypeRecord]*fieldVotes),
		memo:  make(map[Type]Type),
	}
	for sub := range f.subtypes {
		o.vote(f.super, sub)
	}
	return o.reorder(f.super)
}

type fieldOrderer struct {
	sctx  *Context
	votes map[*TypeRecord]*fieldVotes
	memo  map[Type]Type
}

// fieldVotes holds the field orders of the fused record types for a record
// type of the supertype, where each order is a list of indexes of the
// supertype's fields.
type fieldVotes struct {
	orders [][]int
}

func (o *fieldOrderer) vote(super, sub Type) {
	sub = noSuper(sub)
	if union, ok := sub.(*TypeUnion); ok {
		if _, ok := super.(*TypeUnion); !ok {
			// The members of sub were fused into the single type super.
			for _, t := range union.Types {
				o.vote(super, t)
			}
			return
		}
	}
	switch super := super.(type) {
	case *TypeRecord:
		sub, ok := sub.(*TypeRecord)
		if !ok {
			return
		}
		o.voteRecord(super, sub)
		for _, field := range sub.Fields {
			if k, ok := super.IndexOfField(field.Name); ok {
				o.vote(super.Fields[k].Type, field.Type)
			}
		}
	case *TypeArray:
		if sub, ok := sub.(*TypeArray); ok {
			o.vote(super.Type, sub.Type)
		}
	case *TypeSet:
		if sub, ok := sub.(*TypeSet); ok {
			o.vote(super.Type, sub.Type)
		}
	case *TypeMap:
		if sub, ok := sub.(*TypeMap); ok {
			o.vote(super.KeyType, sub.KeyType)
			o.vote(super.ValType, sub.ValType)
		}
	case *TypeError:
		if sub, ok := sub.(*TypeError); ok {
			o.vote(super.Type, sub.Type)
		}
	case *TypeOption:
		if sub, ok := sub.(*TypeOption); ok {
			o.vote(super.Type, sub.Type)
		}
	case *TypeUnion:
		if sub, ok := sub.(*TypeUnion); ok {
			for _, t := range sub.Types {
				o.vote(super, t)
			}
			return
		}
		// A union of the supertype has at most one unnamed type of each
		// complex kind, into which sub was fused.
		if sub.Kind() == PrimitiveKind || IsTypeNamed(sub) || IsTypeRef(sub) {
			return
		}
		for _, t := range super.Types {
			if t.Kind() == sub.Kind() && !IsTypeNamed(t) && !IsTypeRef(t) {
				o.vote(t, sub)
				return
			}
		}
	}
	// Named types are barriers to fusion so their bodies aren't reordered.
}

func (o *fieldOrderer) voteRecord(super, sub *TypeRecord) {
	v, ok := o.votes[super]
	if !ok {
		v = &fieldVotes{}
		o.votes[super] = v
	}
	order := make([]int, 0, len(sub.Fields))
	for _, field := range sub.Fields {
		if k, ok := super.IndexOfField(field.Name); ok {
			order = append(order, k)
		}
	}
	v.orders = append(v.orders, order)
}

// reorder returns typ with the fields of its record types ordered by the
// votes.
func (o *fieldOrderer) reorder(typ Type) Type {
	if out, ok := o.memo[typ]; ok {
		return out
	}
	var out Type
	switch typ := typ.(type) {
	case *TypeRecord:
		fields := make([]Field, len(typ.Fields))
		for k, field := range typ.Fields {
			fields[k] = NewField(field.Name, o.reorder(field.Type))
		}
		if v, ok := o.votes[typ]; ok {
			fields = v.rank(fields)
		}
		out = o.sctx.MustLookupTypeRecord(fields)
	case *TypeArray:
		out = o.sctx.LookupTypeArray(o.reorder(typ.Type))
	case *TypeSet:
		out = o.sctx.LookupTypeSet(o.reorder(typ.Type))
	case *TypeMap:
		out = o.sctx.LookupTypeMap(o.reorder(typ.KeyType), o.reorder(typ.ValType))
	case *TypeError:
		out = o.sctx.LookupTypeError(o.reorder(typ.Type))
	case *TypeOption:
		out = o.sctx.LookupTypeOption(o.reorder(typ.Type))
	case *TypeUnion:
		types := make([]Type, len(typ.Types))
		for k, t := range typ.Types {
			types[k] = o.reorder(t)
		}
		out = o.sctx.MustLookupTypeUnion(types)
	default:
		out = typ
	}
	o.memo[typ] = out
	return out
}

// rank returns fields, which are in the order of the record type for which
// v holds votes, ordered by the votes.  It repeatedly takes, from the fields
// not yet taken, the best field (by Copeland score, then net margin, then
// name, where scores are over the fields not yet taken) that no other such
// field beats.  When the majority relation has no cycles (e.g., the fused
// types agree on the relative order of the fields they share), no fused
// type's field order is contradicted.  When every remaining field is beaten
// (i.e., there is a cycle), the best remaining field is taken.  Scoring over
// the remaining fields keeps a field from being penalized for losing to a
// field that has already been taken.
func (v *fieldVotes) rank(fields []Field) []Field {
	n := len(fields)
	if out, ok := v.chain(n); ok {
		return permute(fields, out)
	}
	return v.rankByMargins(fields)
}

// rankByMargins is rank computed from the pairwise margins, which takes time
// and space quadratic in the number of fields.
func (v *fieldVotes) rankByMargins(fields []Field) []Field {
	n := len(fields)
	margins := v.margins(n)
	copeland := make([]int, n)
	net := make([]int, n)
	// beaten[i] is the number of remaining fields that beat field i.
	beaten := make([]int, n)
	for i := range n {
		for j, margin := range margins[i] {
			if j == i {
				continue
			}
			switch {
			case margin > 0:
				copeland[i]++
			case margin < 0:
				copeland[i]--
				beaten[i]++
			}
			net[i] += int(margin)
		}
	}
	better := func(i, j int) bool {
		if copeland[i] != copeland[j] {
			return copeland[i] > copeland[j]
		}
		if net[i] != net[j] {
			return net[i] > net[j]
		}
		return fields[i].Name < fields[j].Name
	}
	taken := make([]bool, n)
	out := make([]Field, 0, n)
	for range n {
		best, bestUnbeaten := -1, false
		for i := range n {
			if taken[i] {
				continue
			}
			unbeaten := beaten[i] == 0
			if best < 0 || (unbeaten && !bestUnbeaten) || (unbeaten == bestUnbeaten && better(i, best)) {
				best, bestUnbeaten = i, unbeaten
			}
		}
		taken[best] = true
		out = append(out, fields[best])
		// Remove best from the scores of the remaining fields.
		for j, margin := range margins[best] {
			if taken[j] {
				continue
			}
			switch {
			case margin > 0:
				beaten[j]--
				copeland[j]++
			case margin < 0:
				copeland[j]--
			}
			net[j] += int(margin)
		}
	}
	return out
}

// chain returns the field order that rank would compute, in linear time, when
// the fused field orders agree and together determine a single order, i.e.,
// when the graph whose edges join adjacent fields of each order is acyclic
// and has a unique topological order (e.g., when there is a single fused
// record type or the fused types share their fields in the same order).
// Then the majority relation agrees with that order, and each field is beaten
// by its predecessor, so at each step of rank the first remaining field is
// the only one no remaining field beats.  Otherwise, chain returns false.
func (v *fieldVotes) chain(n int) ([]int, bool) {
	succs := make([][]int, n)
	indegree := make([]int, n)
	for _, order := range v.orders {
		for k := 1; k < len(order); k++ {
			succs[order[k-1]] = append(succs[order[k-1]], order[k])
			indegree[order[k]]++
		}
	}
	// Kahn's algorithm where the order is unique only if there is a single
	// field ready at each step.
	ready := -1
	for i := range n {
		if indegree[i] == 0 {
			if ready >= 0 {
				return nil, false
			}
			ready = i
		}
	}
	out := make([]int, 0, n)
	for ready >= 0 {
		x := ready
		ready = -1
		out = append(out, x)
		for _, y := range succs[x] {
			if indegree[y]--; indegree[y] == 0 {
				if ready >= 0 {
					return nil, false
				}
				ready = y
			}
		}
	}
	// A cycle leaves fields out.
	return out, len(out) == n
}

// margins returns the pairwise margins of the fields, where margins[x][y] is
// the number of orders in which x precedes y minus the number in which y
// precedes x.
func (v *fieldVotes) margins(n int) [][]int32 {
	margins := make([][]int32, n)
	for i := range margins {
		margins[i] = make([]int32, n)
	}
	for _, order := range v.orders {
		for i, x := range order {
			for _, y := range order[i+1:] {
				margins[x][y]++
				margins[y][x]--
			}
		}
	}
	return margins
}

func permute(fields []Field, order []int) []Field {
	out := make([]Field, len(order))
	for k, i := range order {
		out[k] = fields[i]
	}
	return out
}
