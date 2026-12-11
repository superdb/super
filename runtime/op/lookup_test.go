package op_test

import (
	"context"
	"fmt"
	"testing"

	"github.com/stretchr/testify/require"
	"github.com/superdb/super"
	"github.com/superdb/super/db"
	"github.com/superdb/super/order"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/pkg/storage"
	"github.com/superdb/super/runtime/op"
	"github.com/superdb/super/sup"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vio"
	"go.uber.org/zap"
)

// loadRows loads the rows {k:<key>,content:<msg>} into table as one commit.
func loadRows(t *testing.T, ctx context.Context, sctx *super.Context, table *db.Table, rows map[string]string) {
	var vals []string
	for k, msg := range rows {
		vals = append(vals, fmt.Sprintf("{k:%q,content:%q}", k, msg))
	}
	loadSUP(t, ctx, sctx, table, vals)
}

// loadSUP loads the values in SUP text vals into table as one commit.
func loadSUP(t *testing.T, ctx context.Context, sctx *super.Context, table *db.Table, vals []string) {
	b := vector.NewDynamicValueBuilder()
	for _, s := range vals {
		val, err := sup.ParseValue(sctx, s)
		require.NoError(t, err)
		b.Write(val)
	}
	branch, err := table.OpenBranchByName(ctx, "main")
	require.NoError(t, err)
	_, err = branch.Load(ctx, sctx, vio.NewPuller(b.Build(sctx)), "", "", "")
	require.NoError(t, err)
}

func key(n int) string {
	return fmt.Sprintf("k%05d", n)
}

func TestLookup(t *testing.T) {
	ctx := context.Background()
	sctx := super.NewContext()
	root, err := db.Create(ctx, storage.NewLocalEngine(), zap.NewNop(), storage.MustParseURI(t.TempDir()))
	require.NoError(t, err)
	sortKeys := order.SortKeys{order.NewSortKey(order.Asc, field.Path{"k"})}
	table, err := root.CreateTable(ctx, "msgs", sortKeys, 0, 100, nil, false)
	require.NoError(t, err)
	// Three commits of 1000 rows each, whose keys interleave, so each
	// object spans the same key range in 10 frames of 100 rows.
	for c := range 3 {
		rows := make(map[string]string)
		for i := range 1000 {
			n := 3*i + c
			rows[key(n)] = fmt.Sprintf("message %d", n)
		}
		loadRows(t, ctx, sctx, table, rows)
	}
	commit, err := root.CommitObject(ctx, table.ID, "main")
	require.NoError(t, err)
	lookup := op.NewLookup(ctx, sctx, table, commit, field.Path{"k"})
	get := func(keys ...string) []*super.Value {
		var vals []super.Value
		for _, k := range keys {
			vals = append(vals, super.NewString(k))
		}
		rows, err := lookup.Get(vals)
		require.NoError(t, err)
		return rows
	}

	// A key is found by reading at most one candidate frame from each of
	// the three objects whose key range holds it.
	rows := get(key(7))
	require.NotNil(t, rows[0])
	require.Equal(t, `{k:"k00007",content:"message 7"}`, sup.FormatValue(*rows[0]))
	require.LessOrEqual(t, lookup.FramesRead, 3)
	read := lookup.FramesRead

	// A resolved key and a key outside every object's key range read
	// nothing more.
	rows = get(key(7), "zzz")
	require.NotNil(t, rows[0])
	require.Nil(t, rows[1])
	require.Equal(t, read, lookup.FramesRead)

	// A key in range that isn't in the table is resolved once.
	rows = get("k00007x")
	require.Nil(t, rows[0])
	read = lookup.FramesRead
	get("k00007x")
	require.Equal(t, read, lookup.FramesRead)

	// Looking up every key reads each of the 30 frames exactly once.
	var all []string
	for n := range 3000 {
		all = append(all, key(n))
	}
	rows = get(all...)
	for n, row := range rows {
		require.NotNil(t, row, key(n))
	}
	require.Equal(t, 30, lookup.FramesRead)

	// The row of the most recently written object wins.
	loadRows(t, ctx, sctx, table, map[string]string{key(7): "new"})
	commit, err = root.CommitObject(ctx, table.ID, "main")
	require.NoError(t, err)
	lookup = op.NewLookup(ctx, sctx, table, commit, field.Path{"k"})
	rows = get(key(7))
	require.Equal(t, `{k:"k00007",content:"new"}`, sup.FormatValue(*rows[0]))
}

// TestLookupRecordKeys checks that lookups of record keys (e.g., {trace,n}),
// which sort lexicographically, are pruned by the frames' zone maps, whose
// per-field minimums and maximums bound the keys of a frame.
func TestLookupRecordKeys(t *testing.T) {
	ctx := context.Background()
	sctx := super.NewContext()
	root, err := db.Create(ctx, storage.NewLocalEngine(), zap.NewNop(), storage.MustParseURI(t.TempDir()))
	require.NoError(t, err)
	sortKeys := order.SortKeys{order.NewSortKey(order.Asc, field.Path{"k"})}
	table, err := root.CreateTable(ctx, "chain", sortKeys, 0, 100, nil, false)
	require.NoError(t, err)
	// Ten traces of 300 nodes each in three commits, each of which has
	// every third node of every trace, so each object spans all the keys
	// in 10 frames of 100 rows.
	recordKey := func(trace, n int) string {
		return fmt.Sprintf("{trace:%q,n:%d}", fmt.Sprintf("t%d", trace), n)
	}
	for c := range 3 {
		var vals []string
		for trace := range 10 {
			for i := range 100 {
				n := 3*i + c
				vals = append(vals, fmt.Sprintf("{k:%s,node:%d}", recordKey(trace, n), 300*trace+n))
			}
		}
		loadSUP(t, ctx, sctx, table, vals)
	}
	commit, err := root.CommitObject(ctx, table.ID, "main")
	require.NoError(t, err)
	lookup := op.NewLookup(ctx, sctx, table, commit, field.Path{"k"})
	get := func(keys ...string) []*super.Value {
		var vals []super.Value
		for _, k := range keys {
			val, err := sup.ParseValue(sctx, k)
			require.NoError(t, err)
			vals = append(vals, val)
		}
		rows, err := lookup.Get(vals)
		require.NoError(t, err)
		return rows
	}
	rows := get(recordKey(4, 123))
	require.NotNil(t, rows[0])
	require.Equal(t, `{k:{trace:"t4",n:123},node:1323}`, sup.FormatValue(*rows[0]))
	// Pruning by the componentwise bounds reads at most a frame or two
	// from each object (two where the key's trace spans a frame
	// boundary), well short of the 30 frames in all.
	require.LessOrEqual(t, lookup.FramesRead, 6)
	// A key of a trace that isn't in the table reads nothing more.
	read := lookup.FramesRead
	rows = get(recordKey(99, 0))
	require.Nil(t, rows[0])
	require.Equal(t, read, lookup.FramesRead)
	// Every key is found, reading each frame once.
	var all []string
	for trace := range 10 {
		for n := range 300 {
			all = append(all, recordKey(trace, n))
		}
	}
	for k, row := range get(all...) {
		require.NotNil(t, row, all[k])
	}
	require.Equal(t, 30, lookup.FramesRead)
}
