package op

import (
	"bytes"
	"context"
	"slices"
	"sort"
	"sync"
	"uuid"

	"github.com/superdb/super"
	"github.com/superdb/super/db"
	"github.com/superdb/super/db/data"
	"github.com/superdb/super/order"
	"github.com/superdb/super/runtime/sam/expr"
	"github.com/superdb/super/sbuf"
	"github.com/superdb/super/vector"
	"golang.org/x/sync/errgroup"
)

// Lister enumerates all the data.Objects in a scan.  A Slicer downstream may
// optionally organize objects into non-overlapping partitions for merge on read.
// The optimizer may decide when partitions are necessary based on the order
// sensitivity of the downstream flowgraph.
type Lister struct {
	ctx       context.Context
	sctx      *super.Context
	table     *db.Table
	pruner    *pruner
	group     *errgroup.Group
	marshaler *super.Marshaler
	mu        sync.Mutex
	objects   []*data.Object
	err       error
}

func NewLister(ctx context.Context, sctx *super.Context, table *db.Table, commit uuid.UUID, pruner expr.Evaluator) (*Lister, error) {
	snap, err := table.Snapshot(ctx, commit)
	if err != nil {
		return nil, err
	}
	objects := snap.Select(nil, tableOrder(table))
	return NewListerFromObjects(ctx, sctx, table, objects, pruner), nil
}

func tableOrder(p *db.Table) order.Which {
	sortKey, ok := p.SortKeys.Primary()
	if !ok {
		return order.Asc
	}
	return sortKey.Order
}

func NewListerFromObjects(ctx context.Context, sctx *super.Context, table *db.Table, objects []*data.Object, pruner expr.Evaluator) *Lister {
	// Order the objects by ID, which orders them by when they were written,
	// so the scan is deterministic.  Then, if the table is sorted, order them
	// by key range, keeping write order for equal ranges.
	slices.SortFunc(objects, func(a, b *data.Object) int {
		return bytes.Compare(a.ID[:], b.ID[:])
	})
	if sortKey, ok := table.SortKeys.Primary(); ok {
		sortObjects(objects, sortKey.Order)
	}
	m := super.NewMarshaler(sctx)
	m.Decorate(super.StylePackage)
	l := &Lister{
		ctx:       ctx,
		sctx:      sctx,
		table:     table,
		objects:   objects,
		group:     &errgroup.Group{},
		marshaler: m,
	}
	if pruner != nil {
		l.pruner = newPruner(pruner)
	}
	return l
}

func (l *Lister) Pull(done bool) (vector.Any, error) {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.err != nil {
		return nil, l.err
	}
	for len(l.objects) != 0 {
		o := l.objects[0]
		l.objects = l.objects[1:]
		val, err := l.marshaler.Marshal(o)
		if err != nil {
			l.err = err
			return nil, err
		}
		if !l.pruner.prune(val) {
			return sbuf.Dematerialize(l.sctx, val), nil
		}
	}
	return nil, nil
}

func sortObjects(objects []*data.Object, o order.Which) {
	cmp := expr.NewValueCompareFn(o, o.NullsMax(true))
	lessFunc := func(a, b *data.Object) bool {
		aFrom, aTo, bFrom, bTo := a.Min, a.Max, b.Min, b.Max
		if o == order.Desc {
			aFrom, aTo, bFrom, bTo = aTo, aFrom, bTo, bFrom
		}
		if cmp(aFrom, bFrom) < 0 {
			return true
		}
		if !bytes.Equal(aFrom.Bytes(), bFrom.Bytes()) {
			return false
		}
		if bytes.Equal(aTo.Bytes(), bTo.Bytes()) {
			// If the sort keys are equal for both the first and last values
			// in the object, we return false here so that the stable sort preserves
			// the write order of the objects.
			return false
		}
		return cmp(aTo, bTo) < 0
	}
	sort.SliceStable(objects, func(i, j int) bool {
		return lessFunc(objects[i], objects[j])
	})
}
