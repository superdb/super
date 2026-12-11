package op

import (
	"context"
	"sync"

	"github.com/superdb/super"
	"github.com/superdb/super/db"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/runtime"
	"github.com/superdb/super/runtime/expr"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vio"
)

// Putter buffers the rows a query puts into a branch of a table with put and
// writes them to the branch as one commit when the query's changes are
// flushed (see runtime.Context.Flush).  put is put-if-absent: a row is
// buffered only if neither the branch (as of the commit the query reads) nor
// the buffer has a row with its primary key (the table's primary sort key).
// For content-addressed keys, where a key determines its row, this skips
// rows that are already present without changing the table.  Each buffered
// row is also put into the Lookups of the branch so the query's calls of get
// see it.
//
// Putter is safe for concurrent use.
type Putter struct {
	rctx    *runtime.Context
	table   *db.Table
	branch  string
	keyPath field.Path

	mu      sync.Mutex
	check   *Lookup
	lookups []*Lookup
	rows    map[string]super.Value
	ids     []string // ids of rows in the order they were put
}

func NewPutter(rctx *runtime.Context, table *db.Table, branch string, keyPath field.Path) *Putter {
	p := &Putter{
		rctx:    rctx,
		table:   table,
		branch:  branch,
		keyPath: keyPath,
		rows:    make(map[string]super.Value),
	}
	rctx.OnFlush(p.Flush)
	return p
}

// SetCheck sets the Lookup p checks for keys that are already present.
func (p *Putter) SetCheck(l *Lookup) {
	p.mu.Lock()
	defer p.mu.Unlock()
	p.check = l
}

// AddLookup adds a Lookup of p's branch that buffered rows are put into,
// including the rows already buffered.
func (p *Putter) AddLookup(l *Lookup) {
	p.mu.Lock()
	defer p.mu.Unlock()
	p.lookups = append(p.lookups, l)
	for _, id := range p.ids {
		l.Put(id, p.rows[id])
	}
}

// Put puts each of rows if its key is absent and returns the rows' keys,
// with an error value for a row that has no key.
func (p *Putter) Put(rows []super.Value) []super.Value {
	keys := make([]super.Value, len(rows))
	ids := make([]string, len(rows))
	for k, row := range rows {
		key := row.DerefPath(p.keyPath)
		switch {
		case key == nil || key.IsMissing():
			keys[k] = p.rctx.Sctx.WrapError("put: value has no primary key "+p.keyPath.String(), row)
		case key.IsError():
			keys[k] = key.Copy()
		default:
			keys[k] = key.Copy()
			ids[k] = keyID(*key)
		}
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	// Check the branch for the keys that aren't buffered.
	var checkKeys []super.Value
	var checkSlots []int
	for k, id := range ids {
		if id == "" {
			continue
		}
		if _, ok := p.rows[id]; !ok {
			checkKeys = append(checkKeys, keys[k])
			checkSlots = append(checkSlots, k)
		}
	}
	present := make(map[int]bool)
	if p.check != nil && len(checkKeys) > 0 {
		found, err := p.check.Get(checkKeys)
		if err != nil {
			errVal := p.rctx.Sctx.NewErrorf("put: %s", err)
			for _, k := range checkSlots {
				keys[k] = errVal
				ids[k] = ""
			}
		} else {
			for j, row := range found {
				if row != nil {
					present[checkSlots[j]] = true
				}
			}
		}
	}
	for k, id := range ids {
		if id == "" {
			continue
		}
		if _, ok := p.rows[id]; ok || present[k] {
			continue
		}
		row := rows[k].Copy()
		p.rows[id] = row
		p.ids = append(p.ids, id)
		for _, l := range p.lookups {
			l.Put(id, row)
		}
	}
	return keys
}

// Flush writes the buffered rows to the branch as one commit.
func (p *Putter) Flush() error {
	p.mu.Lock()
	if len(p.ids) == 0 {
		p.mu.Unlock()
		return nil
	}
	b := vector.NewDynamicValueBuilder()
	for _, id := range p.ids {
		b.Write(p.rows[id])
	}
	// The flushed rows stay in the lookups, so later puts in the query
	// (e.g., after a load flushes) still find them.
	p.rows = make(map[string]super.Value)
	p.ids = nil
	p.mu.Unlock()
	// The query's context is canceled when its output is done, before
	// its changes are flushed, so the commit doesn't use it.
	ctx := context.WithoutCancel(p.rctx.Context)
	branch, err := p.table.OpenBranchByName(ctx, p.branch)
	if err != nil {
		return err
	}
	sctx := p.rctx.Sctx
	_, err = branch.Load(ctx, sctx, vio.NewPuller(b.Build(sctx)), "", "", "")
	return err
}

// Put is an expression that puts the value of its row expression into a
// table (see Putter) and evaluates to a ref to the row, i.e., the value's
// primary key with a ref type for the table (see super.TypeRef).
type Put struct {
	sctx   *super.Context
	putter *Putter
	row    expr.Evaluator

	mu   sync.Mutex
	refs map[super.Type]*super.TypeRef // ref types by key type
}

func NewPut(sctx *super.Context, putter *Putter, row expr.Evaluator) *Put {
	return &Put{sctx: sctx, putter: putter, row: row}
}

func (p *Put) Eval(this vector.Any) vector.Any {
	vec := p.row.Eval(this)
	n := vec.Len()
	var b scode.Builder
	out := make([]super.Value, n)
	var rows []super.Value
	var slots []uint32
	for slot := range n {
		row := vector.ValueAt(&b, vec, slot)
		if row.IsError() {
			out[slot] = row.Copy()
			continue
		}
		rows = append(rows, row.Copy())
		slots = append(slots, slot)
	}
	for k, key := range p.putter.Put(rows) {
		if !key.IsError() {
			key = super.NewValue(p.refType(key.Type()), key.Bytes())
		}
		out[slots[k]] = key
	}
	builder := vector.NewDynamicValueBuilder()
	for _, val := range out {
		builder.Write(val)
	}
	return builder.Build(p.sctx)
}

// refType returns the type of refs to p's table with keys of type key.
func (p *Put) refType(key super.Type) *super.TypeRef {
	p.mu.Lock()
	defer p.mu.Unlock()
	typ, ok := p.refs[key]
	if !ok {
		typ = p.sctx.LookupTypeRef(p.putter.table.ID, key)
		if p.refs == nil {
			p.refs = make(map[super.Type]*super.TypeRef)
		}
		p.refs[key] = typ
	}
	return typ
}
