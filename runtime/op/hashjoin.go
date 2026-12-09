package op

import (
	"context"
	"sync/atomic"

	"github.com/superdb/super"
	"github.com/superdb/super/runtime"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vhash"
	"github.com/superdb/super/vector/vio"
	"golang.org/x/sync/errgroup"
)

type HashJoin struct {
	rctx       *runtime.Context
	style      string
	left       vio.Puller
	right      vio.Puller
	leftKey    expr.Evaluator
	rightKey   expr.Evaluator
	leftAlias  string
	rightAlias string

	// State for the current run, reset at EOS.
	run joinRun
}

type joinRun struct {
	tables           *joinTables
	probe            vio.Puller
	buildRight       bool
	out              []vector.Any // output not yet returned
	drainedUnmatched bool
}

func NewHashJoin(rctx *runtime.Context, style string, left, right vio.Puller,
	leftKey, rightKey expr.Evaluator, leftAlias, rightAlias string) *HashJoin {
	if style == "right" {
		leftKey, rightKey = rightKey, leftKey
		left, right = right, left
	}
	if style == "cross" {
		panic("cross join not compatible with hash join")
	}
	return &HashJoin{
		rctx:       rctx,
		style:      style,
		left:       left,
		right:      right,
		leftKey:    expr.NewHashKey(rctx.Sctx, leftKey),
		rightKey:   expr.NewHashKey(rctx.Sctx, rightKey),
		leftAlias:  leftAlias,
		rightAlias: rightAlias,
	}
}

func (h *HashJoin) Pull(done bool) (vector.Any, error) {
	if done {
		_, err := h.left.Pull(true)
		if err == nil {
			_, err = h.right.Pull(true)
		}
		h.run = joinRun{}
		return nil, err
	}
	if h.run.tables == nil {
		// Read from both parents until one reaches EOS and build the
		// table from it.
		leftBuf, rightBuf, err := pullRace(h.rctx.Context, h.left, h.right)
		if err != nil {
			return nil, err
		}
		h.buildTable(leftBuf, rightBuf, rightBuf.EOS)
	}
	vec, err := h.next()
	if vec == nil || err != nil {
		h.run = joinRun{}
	}
	return vec, err
}

func (h *HashJoin) buildTable(leftBuf, rightBuf *bufPuller, buildRight bool) {
	h.run = joinRun{buildRight: buildRight}
	if buildRight {
		h.run.tables = newJoinTables(rightBuf.vecs, h.rightKey)
		h.run.probe = leftBuf
		return
	}
	h.run.tables = newJoinTables(leftBuf.vecs, h.leftKey)
	h.run.probe = rightBuf
	if h.style != "inner" {
		for _, t := range h.run.tables.order {
			t.hits = make([]bool, t.hash.Len())
		}
	}
}

func (h *HashJoin) next() (vector.Any, error) {
	r := &h.run
	for len(r.out) == 0 {
		vec, err := r.probe.Pull(false)
		if err != nil {
			return nil, err
		}
		if vec == nil {
			if !r.buildRight && h.style != "inner" && !r.drainedUnmatched {
				r.drainedUnmatched = true
				h.drainUnmatched()
				continue
			}
			return nil, nil
		}
		if r.buildRight {
			h.probeLeft(vec)
		} else {
			h.probeRight(vec)
		}
	}
	vec := r.out[0]
	r.out = r.out[1:]
	return vec, nil
}

// probeLeft probes the tables, built from the right side, with left rows.
func (h *HashJoin) probeLeft(vec vector.Any) {
	r := &h.run
	// Rip the keys by type (and union member) and pick the rows that go with
	// each.  Output is queued by emit, so a None stands in for Apply's.
	vector.Apply(vector.ApplyRipUnions, func(vecs ...vector.Any) vector.Any {
		keys, rows := vecs[0], vecs[1]
		if keys.Type() == super.TypeMissing {
			return vector.NewNone(keys.Len())
		}
		t := r.tables.byType[keys.Type()]
		if t == nil {
			if h.style != "inner" {
				h.emit(rows, nil)
			}
			return vector.NewNone(keys.Len())
		}
		var leftIdx, rightIdx, unmatched []uint32
		for i, id := range t.hash.Find([]vector.Any{keys}) {
			if id == vhash.Miss {
				unmatched = append(unmatched, uint32(i))
				continue
			}
			if h.style == "anti" {
				continue
			}
			for _, row := range t.group(id) {
				leftIdx = append(leftIdx, uint32(i))
				rightIdx = append(rightIdx, row)
			}
		}
		if len(leftIdx) > 0 {
			h.emit(vector.Pick(rows, leftIdx), vector.Pick(t.vec, rightIdx))
		}
		if len(unmatched) > 0 && h.style != "inner" {
			h.emit(vector.Pick(rows, unmatched), nil)
		}
		return vector.NewNone(keys.Len())
	}, h.leftKey.Eval(vec), &vector.NoRip{Any: vec})
}

// probeRight probes the tables, built from the left side, with right rows.
func (h *HashJoin) probeRight(vec vector.Any) {
	r := &h.run
	// See probeLeft.
	vector.Apply(vector.ApplyRipUnions, func(vecs ...vector.Any) vector.Any {
		keys, rows := vecs[0], vecs[1]
		t := r.tables.byType[keys.Type()]
		if t == nil {
			// No left row has a key of this type (or it's missing or
			// null).
			return vector.NewNone(keys.Len())
		}
		var leftIdx, rightIdx []uint32
		for i, id := range t.hash.Find([]vector.Any{keys}) {
			if id == vhash.Miss {
				continue
			}
			if t.hits != nil {
				t.hits[id] = true
			}
			if h.style == "anti" {
				continue
			}
			for _, row := range t.group(id) {
				leftIdx = append(leftIdx, row)
				rightIdx = append(rightIdx, uint32(i))
			}
		}
		if len(leftIdx) > 0 {
			h.emit(vector.Pick(t.vec, leftIdx), vector.Pick(rows, rightIdx))
		}
		return vector.NewNone(keys.Len())
	}, h.rightKey.Eval(vec), &vector.NoRip{Any: vec})
}

// drainUnmatched emits the left rows of the tables that matched no right row.
func (h *HashJoin) drainUnmatched() {
	for _, t := range h.run.tables.order {
		if index := t.unmatched(); len(index) > 0 {
			h.emit(vector.Pick(t.vec, index), nil)
		}
	}
}

func (h *HashJoin) emit(l, r vector.Any) {
	if h.style == "right" {
		l, r = r, l
	}
	var names []string
	var vecs []vector.Any
	if l != nil {
		names = append(names, h.leftAlias)
		vecs = append(vecs, l)
	}
	if r != nil {
		names = append(names, h.rightAlias)
		vecs = append(vecs, r)
	}
	out := vector.Apply(vector.ApplyNone, func(vecs ...vector.Any) vector.Any {
		fields := make([]super.Field, len(vecs))
		for k, vec := range vecs {
			fields[k] = super.Field{Name: names[k], Type: vec.Type()}
		}
		return vector.NewRecord(h.rctx.Sctx.MustLookupTypeRecord(fields), vecs, vecs[0].Len())
	}, vecs...)
	h.run.out = append(h.run.out, out)
}

// pullRace pulls from a and b concurrently until one reaches EOS.  It returns
// bufPullers for a and b containing the vectors pulled from each.
func pullRace(ctx context.Context, a, b vio.Puller) (*bufPuller, *bufPuller, error) {
	var aBuf, bBuf *bufPuller
	var done atomic.Bool
	group, ctx := errgroup.WithContext(ctx)
	group.Go(func() error {
		var err error
		aBuf, err = pullUntilEOSOrDone(ctx, &done, a)
		return err
	})
	group.Go(func() error {
		var err error
		bBuf, err = pullUntilEOSOrDone(ctx, &done, b)
		return err
	})
	err := group.Wait()
	return aBuf, bBuf, err
}

func pullUntilEOSOrDone(ctx context.Context, done *atomic.Bool, parent vio.Puller) (*bufPuller, error) {
	b := &bufPuller{puller: parent}
	for ctx.Err() == nil && !done.Load() {
		vec, err := parent.Pull(false)
		if vec == nil || err != nil {
			done.Store(true)
			b.EOS = true
			return b, err
		}
		b.vecs = append(b.vecs, vec)
	}
	return b, nil
}

type bufPuller struct {
	vecs   []vector.Any
	EOS    bool
	puller vio.Puller
	done   bool
}

func (b *bufPuller) Pull(done bool) (vector.Any, error) {
	if done {
		if !b.EOS {
			return b.pull(done)
		}
		return nil, nil
	}
	if len(b.vecs) > 0 {
		vec := b.vecs[0]
		b.vecs = b.vecs[1:]
		return vec, nil
	}
	if b.EOS {
		return nil, nil
	}
	return b.pull(false)
}

func (b *bufPuller) pull(done bool) (vector.Any, error) {
	if b.done {
		return nil, nil
	}
	vec, err := b.puller.Pull(done)
	if vec == nil || err != nil {
		b.done = true
	}
	return vec, err
}
