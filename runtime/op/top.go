package op

import (
	"slices"

	"github.com/superdb/super"
	"github.com/superdb/super/order"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/runtime/sam/op/sort"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vio"
)

// Top returns the first limit values of its input in the order of its sort
// expressions.  It evaluates the sort keys a vector at a time and keeps
// references to the rows that may be among the first limit.  When the vectors
// those rows belong to hold more than 4*limit rows, Top copies the rows it
// keeps into a vector of their own so the others can be freed.  The order of
// values whose sort keys are equal is the order in which they were received.
type Top struct {
	sctx         *super.Context
	parent       vio.Puller
	limit        int
	exprs        []expr.SortExpr
	guessReverse bool

	cmp        *expr.Comparator
	eos        bool
	rows       []topRow // First limit rows merged so far, in order
	candidates []topRow // Rows not yet merged into rows
	spare      []topRow // Buffer for merge
	pinned     int      // Number of rows in the vectors that rows and candidates refer to (an upper bound)
}

// topRow refers to a row of a vector received by Top.
type topRow struct {
	batch *topBatch
	slot  uint32
}

type topBatch struct {
	vec  vector.Any
	keys *expr.SortKeys
}

func NewTop(sctx *super.Context, parent vio.Puller, limit int, exprs []expr.SortExpr, guessReverse bool) *Top {
	return &Top{
		sctx:         sctx,
		parent:       parent,
		limit:        limit,
		exprs:        exprs,
		guessReverse: guessReverse,
	}
}

func (t *Top) Pull(done bool) (vector.Any, error) {
	if t.eos {
		t.eos = false
		return nil, nil
	}
	for {
		vec, err := t.parent.Pull(done)
		if err != nil {
			return nil, err
		}
		if vec == nil {
			t.merge()
			t.pinned = 0
			if done || len(t.rows) == 0 {
				t.rows = nil
				return nil, nil
			}
			t.eos = true
			return t.result(), nil
		}
		if vec.Len() > 0 {
			t.consume(vec)
		}
	}
}

func (t *Top) consume(vec vector.Any) {
	if t.cmp == nil {
		t.cmp = t.newComparator(vec)
	}
	batch := &topBatch{vec, t.cmp.Eval(vec)}
	var kept bool
	for slot := range vec.Len() {
		row := topRow{batch, slot}
		if len(t.rows) == t.limit && t.compare(row, t.rows[t.limit-1]) >= 0 {
			continue
		}
		t.candidates = append(t.candidates, row)
		kept = true
		if len(t.candidates) == t.limit {
			t.merge()
		}
	}
	if kept {
		t.pinned += int(vec.Len())
	}
	if t.pinned > 4*t.limit {
		t.merge()
		t.compact()
	}
}

// newComparator returns a comparator for t.exprs or, if there are none, for a
// sort key guessed from the first value of vec.
func (t *Top) newComparator(vec vector.Any) *expr.Comparator {
	exprs := t.exprs
	if len(exprs) == 0 {
		path := sort.GuessSortKey(vector.ValueAt(scode.NewBuilder(), vec, 0))
		o := order.Asc
		if t.guessReverse {
			o = order.Desc
		}
		exprs = []expr.SortExpr{expr.NewSortExpr(expr.NewDottedExpr(t.sctx, path.Chain()), o, order.NullsLast)}
	}
	return expr.NewComparator(exprs...)
}

func (t *Top) compare(a, b topRow) int {
	return t.cmp.Compare(a.batch.keys, a.slot, b.batch.keys, b.slot)
}

// merge sorts t.candidates and merges them into t.rows, keeping the first
// t.limit rows.  A row of t.rows precedes a candidate with equal sort keys
// since it was received first.
func (t *Top) merge() {
	if len(t.candidates) == 0 {
		return
	}
	slices.SortStableFunc(t.candidates, t.compare)
	rows, candidates := t.rows, t.candidates
	n := min(t.limit, len(rows)+len(candidates))
	merged := t.spare[:0]
	for len(merged) < n {
		if len(candidates) == 0 || len(rows) > 0 && t.compare(rows[0], candidates[0]) <= 0 {
			merged = append(merged, rows[0])
			rows = rows[1:]
		} else {
			merged = append(merged, candidates[0])
			candidates = candidates[1:]
		}
	}
	clear(t.rows)
	clear(t.candidates)
	t.rows, t.spare = merged, t.rows[:0]
	t.candidates = t.candidates[:0]
}

// compact copies the rows of t.rows into a vector of their own.
func (t *Top) compact() {
	var b scode.Builder
	builder := vector.NewDynamicValueBuilder()
	for _, row := range t.rows {
		// Copy since some value builders keep the bytes they are given.
		builder.Write(vector.ValueAt(&b, row.batch.vec, row.slot).Copy())
	}
	vec := builder.Build(t.sctx)
	batch := &topBatch{vec, t.cmp.Eval(vec)}
	for i := range t.rows {
		t.rows[i] = topRow{batch, uint32(i)}
	}
	t.pinned = len(t.rows)
}

// result returns a vector of t.rows and resets t.rows.
func (t *Top) result() vector.Any {
	tagOf := make(map[*topBatch]uint32)
	var batches []*topBatch
	var indexes [][]uint32
	tags := make([]uint32, len(t.rows))
	for i, row := range t.rows {
		tag, ok := tagOf[row.batch]
		if !ok {
			tag = uint32(len(batches))
			tagOf[row.batch] = tag
			batches = append(batches, row.batch)
			indexes = append(indexes, nil)
		}
		tags[i] = tag
		indexes[tag] = append(indexes[tag], row.slot)
	}
	t.rows = nil
	views := make([]vector.Any, len(batches))
	for tag, batch := range batches {
		views[tag] = vector.Pick(batch.vec, indexes[tag])
	}
	if len(views) == 1 {
		return views[0]
	}
	return vector.Stitch(vector.NewDynamic(tags, views))
}
