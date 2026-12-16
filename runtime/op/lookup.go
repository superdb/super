package op

import (
	"bytes"
	"context"
	"encoding/binary"
	"io"
	"slices"
	"sync"
	"uuid"

	"github.com/superdb/super"
	"github.com/superdb/super/db"
	"github.com/superdb/super/db/data"
	"github.com/superdb/super/order"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/runtime/expr"
	samexpr "github.com/superdb/super/runtime/sam/expr"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/sio/bsupio"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vio"
)

// Lookup looks up the values (rows) of a table by its primary key (the
// table's primary sort key) at a commit, loading the data lazily and caching
// it for the life of a query.  The data objects of the commit are listed on
// first use.  To look up keys that aren't cached, Lookup finds the objects
// whose key range may hold them, reads the zone maps of those objects (once
// per object) to find the column frames whose key range may hold them, and
// reads those frames (once per frame), caching every row of each frame by
// its key.  A key is then resolved: it's either cached or not in the table,
// so it's never looked up again.  When a key is in more than one row, which
// row is returned is undefined; this implementation returns the row of the
// most recently written object.
//
// The cache isn't bounded: a query that looks up keys from many frames keeps
// all of their rows in memory until it ends.
//
// Lookup is safe for concurrent use.
type Lookup struct {
	ctx     context.Context
	sctx    *super.Context
	table   *db.Table
	commit  uuid.UUID
	keyPath field.Path
	cmp     samexpr.CompareFn

	mu       sync.Mutex
	objects  []*lookupObject
	rows     map[string]lookupRow
	resolved map[string]struct{}
	// FramesRead is the number of frames read (for testing).
	FramesRead int
}

type lookupRow struct {
	val super.Value
	age int // index of the row's object in write order
}

type lookupObject struct {
	object *data.Object
	age    int
	// frames are the object's column frames, which are known once its
	// zone maps are read.  If noStats is true, the object has frames
	// without zone maps and is read in full.
	frames  []lookupFrame
	statsOK bool
	noStats bool
	readAll bool
	reader  io.ReaderAt
	closer  io.Closer
}

type lookupFrame struct {
	stats bsupio.FrameStats
	read  bool
}

// NewLookup returns a Lookup of table at commit, whose primary key is
// keyPath.
func NewLookup(ctx context.Context, sctx *super.Context, table *db.Table, commit uuid.UUID, keyPath field.Path) *Lookup {
	return &Lookup{
		ctx:      ctx,
		sctx:     sctx,
		table:    table,
		commit:   commit,
		keyPath:  keyPath,
		cmp:      samexpr.NewValueCompareFn(order.Asc, order.NullsLast),
		rows:     make(map[string]lookupRow),
		resolved: make(map[string]struct{}),
	}
}

// Get returns the row for each of keys or nil if a key isn't in the table.
func (l *Lookup) Get(keys []super.Value) ([]*super.Value, error) {
	l.mu.Lock()
	defer l.mu.Unlock()
	var missing []super.Value
	ids := make([]string, len(keys))
	for k, key := range keys {
		ids[k] = keyID(key)
		if _, ok := l.resolved[ids[k]]; !ok {
			missing = append(missing, key)
		}
	}
	if len(missing) > 0 {
		if err := l.load(missing); err != nil {
			return nil, err
		}
		for _, key := range missing {
			l.resolved[keyID(key)] = struct{}{}
		}
	}
	out := make([]*super.Value, len(keys))
	for k, id := range ids {
		if row, ok := l.rows[id]; ok {
			out[k] = &row.val
		}
	}
	return out, nil
}

// load reads the frames that may hold keys and aren't read yet.
func (l *Lookup) load(keys []super.Value) error {
	if l.objects == nil {
		if err := l.listObjects(); err != nil {
			return err
		}
	}
	for _, o := range l.objects {
		if o.readAll || !l.mayHold(o.object.Min, o.object.Max, keys) {
			continue
		}
		if err := l.readStats(o); err != nil {
			return err
		}
		if o.noStats {
			if err := l.readObject(o); err != nil {
				return err
			}
			continue
		}
		var offs []int64
		var frames []*lookupFrame
		for k := range o.frames {
			f := &o.frames[k]
			if f.read {
				continue
			}
			if f.stats.Min == nil || f.stats.Max == nil || l.mayHold(*f.stats.Min, *f.stats.Max, keys) {
				offs = append(offs, f.stats.Offset)
				frames = append(frames, f)
			}
		}
		if len(offs) == 0 {
			continue
		}
		puller, err := bsupio.NewFramesReader(l.ctx, l.sctx, o.reader, offs)
		if err != nil {
			return err
		}
		if err := l.index(o, puller); err != nil {
			return err
		}
		for _, f := range frames {
			f.read = true
		}
		l.FramesRead += len(frames)
	}
	return nil
}

func (l *Lookup) listObjects() error {
	l.objects = []*lookupObject{}
	if l.commit == uuid.Nil() {
		// The table has no commits.
		return nil
	}
	snap, err := l.table.Snapshot(l.ctx, l.commit)
	if err != nil {
		return err
	}
	objects := snap.SelectAll()
	// Object IDs order objects by when they were written.
	slices.SortFunc(objects, func(a, b *data.Object) int {
		return bytes.Compare(a.ID[:], b.ID[:])
	})
	for k, object := range objects {
		l.objects = append(l.objects, &lookupObject{object: object, age: k})
	}
	return nil
}

// mayHold returns true if a key of keys may be in the range [min,max].  A
// null min or max (e.g., of an object whose keys are all missing) holds
// nothing it can say anything about, so it may hold any key.
func (l *Lookup) mayHold(min, max super.Value, keys []super.Value) bool {
	if min.IsNull() || max.IsNull() {
		return true
	}
	for _, key := range keys {
		lo, ok1 := l.compareBound(min, key)
		hi, ok2 := l.compareBound(max, key)
		if !ok1 || !ok2 || (lo <= 0 && hi >= 0) {
			return true
		}
	}
	return false
}

// compareBound compares bound, the minimum or maximum key of an object or a
// frame, with key.  Records compare lexicographically in the order of key's
// fields, matching bound's fields by name since a zone map's bounds of a
// record key are records of the minimums and maximums of each of its fields,
// whose order may differ from key's.  These componentwise bounds are bounds
// in the lexicographic order too.  It returns false if bound is missing a
// field of key, in which case it bounds nothing.
func (l *Lookup) compareBound(bound, key super.Value) (int, bool) {
	keyRec, ok1 := super.TypeUnder(key.Type()).(*super.TypeRecord)
	_, ok2 := super.TypeUnder(bound.Type()).(*super.TypeRecord)
	if !ok1 || !ok2 {
		return l.cmp(bound, key), true
	}
	for _, f := range keyRec.Fields {
		k := key.Deref(f.Name)
		b := bound.Deref(f.Name)
		if k == nil || b == nil {
			return 0, false
		}
		c, ok := l.compareBound(*b, *k)
		if !ok {
			return 0, false
		}
		if c != 0 {
			return c, true
		}
	}
	return 0, true
}

func (l *Lookup) readStats(o *lookupObject) error {
	if o.statsOK || o.noStats {
		return nil
	}
	r, err := l.table.OpenObject(l.ctx, o.object)
	if err != nil {
		return err
	}
	o.reader, o.closer = r, r
	stats, ok, err := bsupio.ReadFrameStats(l.sctx, r, l.keyPath)
	if err != nil {
		return err
	}
	if !ok {
		o.noStats = true
		return nil
	}
	o.statsOK = true
	o.frames = make([]lookupFrame, 0, len(stats))
	for _, s := range stats {
		o.frames = append(o.frames, lookupFrame{stats: s})
	}
	return nil
}

func (l *Lookup) readObject(o *lookupObject) error {
	r, err := l.table.OpenObject(l.ctx, o.object)
	if err != nil {
		return err
	}
	defer r.Close()
	puller, err := bsupio.NewReader(l.ctx, l.sctx, r, nil, nil, 1)
	if err != nil {
		return err
	}
	if err := l.index(o, puller); err != nil {
		return err
	}
	o.readAll = true
	return nil
}

// index caches the rows read by puller from object o by their keys.
func (l *Lookup) index(o *lookupObject, puller vio.Puller) error {
	var b scode.Builder
	for {
		vec, err := puller.Pull(false)
		if vec == nil || err != nil {
			return err
		}
		for slot := range vec.Len() {
			row := vector.ValueAt(&b, vec, slot)
			key := row.DerefPath(l.keyPath)
			if key == nil {
				continue
			}
			id := keyID(*key)
			if old, ok := l.rows[id]; ok && old.age > o.age {
				continue
			}
			l.rows[id] = lookupRow{val: row.Copy(), age: o.age}
		}
	}
}

// Put caches row as the row of the key with keyID id (e.g., a row the query
// put into the table) so it's seen by later calls of Get.
func (l *Lookup) Put(id string, row super.Value) {
	l.mu.Lock()
	defer l.mu.Unlock()
	l.rows[id] = lookupRow{val: row, age: len(l.objects) + 1<<30}
	l.resolved[id] = struct{}{}
}

// Close closes the object readers opened by l.
func (l *Lookup) Close() {
	l.mu.Lock()
	defer l.mu.Unlock()
	for _, o := range l.objects {
		if o.closer != nil {
			o.closer.Close()
			o.closer = nil
		}
	}
}

// keyID returns a string that identifies key by its value: keys are equal if
// they have the same underlying type and value.
func keyID(key super.Value) string {
	key = key.Under()
	b := binary.AppendUvarint(nil, uint64(super.TypeID(key.Type())))
	return string(append(b, key.Bytes()...))
}

// Get is an expression that evaluates to the row of a Lookup's table whose
// primary key is the value of its key expression, or none if there is no
// such row.
type Get struct {
	sctx   *super.Context
	lookup *Lookup
	key    expr.Evaluator
}

func NewGet(sctx *super.Context, lookup *Lookup, key expr.Evaluator) *Get {
	return &Get{sctx: sctx, lookup: lookup, key: key}
}

func (g *Get) Eval(this vector.Any) vector.Any {
	keyVec := g.key.Eval(this)
	n := keyVec.Len()
	var b scode.Builder
	keys := make([]super.Value, 0, n)
	var slots []uint32
	errs := make(map[uint32]super.Value)
	for slot := range n {
		key := vector.ValueAt(&b, keyVec, slot)
		if key.IsError() {
			errs[slot] = key.Copy()
			continue
		}
		keys = append(keys, key.Copy())
		slots = append(slots, slot)
	}
	rows, err := g.lookup.Get(keys)
	if err != nil {
		return vector.NewStringError(g.sctx, "get: "+err.Error(), n)
	}
	out := vector.NewDynamicValueBuilder()
	k := 0
	for slot := range n {
		if val, ok := errs[slot]; ok {
			out.Write(val)
			continue
		}
		if k < len(slots) && slots[k] == slot {
			if row := rows[k]; row != nil {
				out.Write(*row)
			} else {
				out.Write(super.None)
			}
			k++
		}
	}
	return out.Build(g.sctx)
}
