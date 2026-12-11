package db

import (
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/superdb/super/db/tables"
	"github.com/superdb/super/pkg/storage"
)

func newTestRoot(t *testing.T) *Root {
	uri, err := storage.ParseURI(t.TempDir())
	require.NoError(t, err)
	root, err := Create(t.Context(), storage.NewLocalEngine(), nil, uri)
	require.NoError(t, err)
	return root
}

// TestStoreChecksFolderConflict checks that tables.Store itself rejects
// folder conflicts, since only its checks are atomic with the change.
func TestStoreChecksFolderConflict(t *testing.T) {
	ctx := t.Context()
	r := newTestRoot(t)
	ab, err := r.CreateTable(ctx, "a/b", nil, 0, 0, nil, false)
	require.NoError(t, err)
	err = r.tables.Add(ctx, tables.NewConfig("a", nil, 0, 0))
	assert.ErrorIs(t, err, tables.ErrFolderConflict)
	err = r.tables.Add(ctx, tables.NewConfig("a/b", nil, 0, 0))
	assert.ErrorIs(t, err, tables.ErrExists)
	c, err := r.CreateTable(ctx, "c", nil, 0, 0, nil, false)
	require.NoError(t, err)
	assert.ErrorIs(t, r.tables.Rename(ctx, c.ID, "a/b/c"), tables.ErrFolderConflict)
	assert.ErrorIs(t, r.tables.Rename(ctx, c.ID, "a"), tables.ErrFolderConflict)
	require.NoError(t, r.tables.Rename(ctx, ab.ID, "a/b/c"))
}

// TestLegacyNames checks that tables whose names predate the name rules keep
// working and can be renamed to valid names.
func TestLegacyNames(t *testing.T) {
	ctx := t.Context()
	r := newTestRoot(t)
	for _, name := range []string{"x//y", "HEAD", "z/"} {
		config := tables.NewConfig(name, nil, 0, 0)
		require.NoError(t, CreateTable(ctx, r.engine, r.logger, r.path, config))
		require.NoError(t, r.tables.Add(ctx, config))
		id, err := r.TableID(ctx, name)
		require.NoError(t, err, name)
		_, err = r.OpenTable(ctx, id)
		require.NoError(t, err, name)
	}
	_, err := r.CreateTable(ctx, "x//y", nil, 0, 0, nil, false)
	assert.ErrorIs(t, err, tables.ErrExists)
	_, err = r.CreateTable(ctx, "x", nil, 0, 0, nil, false)
	assert.ErrorIs(t, err, tables.ErrFolderConflict)
	_, err = r.CreateTable(ctx, "z", nil, 0, 0, nil, false)
	assert.ErrorIs(t, err, tables.ErrFolderConflict)
	id, err := r.TableID(ctx, "x//y")
	require.NoError(t, err)
	assert.ErrorIs(t, r.RenameTable(ctx, id, "x//y"), tables.ErrInvalidName)
	require.NoError(t, r.RenameTable(ctx, id, "x/y"))
	id, err = r.TableID(ctx, "HEAD")
	require.NoError(t, err)
	require.NoError(t, r.RemoveTable(ctx, id))
}
