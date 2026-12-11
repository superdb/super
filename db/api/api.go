package api

import (
	"context"
	"fmt"
	"strings"
	"uuid"

	"github.com/superdb/super"
	"github.com/superdb/super/compiler/srcfiles"
	"github.com/superdb/super/db"
	"github.com/superdb/super/db/commits"
	"github.com/superdb/super/db/tables"
	"github.com/superdb/super/dbid"
	"github.com/superdb/super/runtime"
	"github.com/superdb/super/sbuf"
	"github.com/superdb/super/sio"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vio"
)

func IsRemote(u string) bool {
	return strings.HasPrefix(u, "http://") || strings.HasPrefix(u, "https://")
}

func LookupTableByName(ctx context.Context, db runtime.Database, name string) (*tables.Config, error) {
	b := newBuffer(tables.Config{})
	query := "from :tables | name == args[0]"
	q, err := db.QueryWithArgs(ctx, super.NewContext(), srcfiles.Plain(query), []string{name})
	if err != nil {
		return nil, err
	}
	defer q.Close()
	defer q.Pull(true)
	if err := vio.Copy(b, q); err != nil {
		return nil, err
	}
	switch len(b.results) {
	case 0:
		return nil, fmt.Errorf("%q: %w", name, tables.ErrNotFound)
	case 1:
		table, ok := b.results[0].(*tables.Config)
		if !ok {
			return nil, fmt.Errorf("internal error: table record has wrong type: %T", b.results[0])
		}
		return table, nil
	default:
		return nil, fmt.Errorf("internal error: multiple tables found with same name: %s", name)
	}
}

func GetTables(ctx context.Context, db runtime.Database) ([]*tables.Config, error) {
	b := newBuffer(tables.Config{})
	q, err := db.Query(ctx, super.NewContext(), srcfiles.Plain("from :tables"))
	if err != nil {
		return nil, err
	}
	defer q.Close()
	defer q.Pull(true)
	if err := vio.Copy(b, q); err != nil {
		return nil, err
	}
	var pls []*tables.Config
	for _, r := range b.results {
		pls = append(pls, r.(*tables.Config))
	}
	return pls, nil
}

// GetFolder returns the tables in folder and in any folder beneath it,
// sorted by name.  A trailing "/" on folder is optional.
func GetFolder(ctx context.Context, db runtime.Database, folder string) ([]tables.Config, error) {
	pls, err := GetTables(ctx, db)
	if err != nil {
		return nil, err
	}
	configs := make([]tables.Config, 0, len(pls))
	for _, p := range pls {
		configs = append(configs, *p)
	}
	return tables.InFolder(configs, folder), nil
}

// TableOrFolder is what LookupTableOrFolder found: a table if Folder is
// empty or otherwise a folder and the tables in it.
type TableOrFolder struct {
	TableID uuid.UUID
	Folder  string
	Tables  []tables.Config
}

// LookupTableOrFolder resolves name, which is a table name, table ID, or
// folder name.  A name ending in "/" is a folder.  Another name is a table if
// one has that name or ID and is otherwise a folder.  A name ending in "/"
// with no tables in its folder may be a table whose name predates the rules
// in tables.ValidateName.
func LookupTableOrFolder(ctx context.Context, db runtime.Database, name string) (*TableOrFolder, error) {
	folder, isFolder := strings.CutSuffix(name, "/")
	var tableErr error
	if !isFolder {
		id, err := db.TableID(ctx, name)
		if err == nil {
			return &TableOrFolder{TableID: id}, nil
		}
		tableErr = err
	}
	configs, err := GetFolder(ctx, db, folder)
	if err != nil {
		return nil, err
	}
	if len(configs) > 0 {
		return &TableOrFolder{Folder: folder + "/", Tables: configs}, nil
	}
	if tableErr != nil {
		return nil, tableErr
	}
	if id, err := db.TableID(ctx, name); err == nil {
		return &TableOrFolder{TableID: id}, nil
	}
	if folder != "" {
		if _, err := db.TableID(ctx, folder); err == nil {
			return nil, fmt.Errorf("%s: folder not found (%s is a table)", name, folder)
		}
	}
	return nil, fmt.Errorf("%s: folder not found", name)
}

func LookupTableByID(ctx context.Context, db runtime.Database, id uuid.UUID) (*tables.Config, error) {
	b := newBuffer(tables.Config{})
	query := fmt.Sprintf("from :tables | id == %s", id)
	q, err := db.Query(ctx, super.NewContext(), srcfiles.Plain(query))
	if err != nil {
		return nil, err
	}
	defer q.Close()
	defer q.Pull(true)
	if err := vio.Copy(b, q); err != nil {
		return nil, err
	}
	switch len(b.results) {
	case 0:
		return nil, fmt.Errorf("%s: table not found", id)
	case 1:
		table, ok := b.results[0].(*tables.Config)
		if !ok {
			return nil, fmt.Errorf("internal error: table record has wrong type: %T", b.results[0])
		}
		return table, nil
	default:
		return nil, fmt.Errorf("internal error: multiple tabled found with same id: %s", id)
	}
}

func LookupBranchByName(ctx context.Context, api runtime.Database, tableName, branchName string) (*db.BranchMeta, error) {
	b := newBuffer(db.BranchMeta{})
	query := fmt.Sprintf("from :branches | table.name == '%s' branch.name == '%s'", tableName, branchName)
	q, err := api.Query(ctx, super.NewContext(), srcfiles.Plain(query))
	if err != nil {
		return nil, err
	}
	defer q.Close()
	defer q.Pull(true)
	if err := vio.Copy(b, q); err != nil {
		return nil, err
	}
	switch len(b.results) {
	case 0:
		return nil, fmt.Errorf("%q: branch not found", tableName+"/"+branchName)
	case 1:
		branch, ok := b.results[0].(*db.BranchMeta)
		if !ok {
			return nil, fmt.Errorf("internal error: branch record has wrong type: %T", b.results[0])
		}
		return branch, nil
	default:
		return nil, fmt.Errorf("internal error: multiple branches found with same name: %s", tableName+"/"+branchName)
	}
}

func LookupBranchByID(ctx context.Context, api runtime.Database, id uuid.UUID) (*db.BranchMeta, error) {
	b := newBuffer(db.BranchMeta{})
	query := fmt.Sprintf("from :branches | branch.id == %s", id)
	q, err := api.Query(ctx, super.NewContext(), srcfiles.Plain(query))
	if err != nil {
		return nil, err
	}
	defer q.Close()
	defer q.Pull(true)
	if err := vio.Copy(b, q); err != nil {
		return nil, err
	}
	switch len(b.results) {
	case 0:
		return nil, fmt.Errorf("%s: branch not found", id)
	case 1:
		branch, ok := b.results[0].(*db.BranchMeta)
		if !ok {
			return nil, fmt.Errorf("internal error: branch record has wrong type: %T", b.results[0])
		}
		return branch, nil
	default:
		return nil, fmt.Errorf("internal error: multiple branches found with same id: %s", id)
	}
}

func GetCommit(ctx context.Context, db runtime.Database, tableName, revision string) (*commits.Commit, error) {
	tableID, err := db.TableID(ctx, tableName)
	if err != nil {
		return nil, err
	}
	commit, err := dbid.ParseID(revision)
	if err != nil {
		// LookupBranchByName(ctx. XXX?
		if commit, err = db.CommitObject(ctx, tableID, revision); err != nil {
			return nil, err
		}
	}
	b := newBuffer(commits.Commit{})
	query := fmt.Sprintf("from %q:log | where id == %s", tableID, commit)
	q, err := db.Query(ctx, super.NewContext(), srcfiles.Plain(query))
	if err != nil {
		return nil, err
	}
	defer q.Close()
	defer q.Pull(true)
	if err := vio.Copy(b, q); err != nil {
		return nil, err
	}
	switch len(b.results) {
	case 0:
		return nil, fmt.Errorf("%s: commit not found", commit)
	case 1:
		commit, ok := b.results[0].(*commits.Commit)
		if !ok {
			return nil, fmt.Errorf("internal error: branch record has wrong type: %T", b.results[0])
		}
		return commit, nil
	default:
		return nil, fmt.Errorf("internal error: multiple commits found with same id: %s", commit)
	}
}

type buffer struct {
	unmarshaler *super.Unmarshaler
	results     []any
}

var _ sio.Writer = (*buffer)(nil)

func newBuffer(types ...any) *buffer {
	u := super.NewUnmarshaler()
	u.Bind(types...)
	u.SetContext(super.NewContext())
	return &buffer{unmarshaler: u}
}

func (b *buffer) Push(vec vector.Any) error {
	return sbuf.WriteVec(b, vec)
}

func (b *buffer) Write(val super.Value) error {
	var v any
	if err := b.unmarshaler.Unmarshal(val, &v); err != nil {
		return err
	}
	b.results = append(b.results, v)
	return nil
}
