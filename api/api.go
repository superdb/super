package api

import (
	"context"
	"path"
	"path/filepath"
	"slices"
	"uuid"

	"github.com/superdb/super/compiler/parser"
	"github.com/superdb/super/compiler/srcfiles"
	"github.com/superdb/super/order"
	"github.com/superdb/super/pkg/nano"
	"github.com/superdb/super/vector/vio"
)

const RequestIDHeader = "X-Request-ID"

func RequestIDFromContext(ctx context.Context) string {
	if v := ctx.Value(RequestIDHeader); v != nil {
		return v.(string)
	}
	return ""
}

type Error struct {
	Type              string             `json:"type"`
	Kind              string             `json:"kind"`
	Message           string             `json:"error"`
	CompilationErrors srcfiles.ErrorList `json:"compilation_errors,omitempty"`
}

func (e Error) Error() string {
	return e.Message
}

type VersionResponse struct {
	Version string `json:"version"`
}

type TablePostRequest struct {
	Name      string         `json:"name"`
	SortKeys  order.SortKeys `json:"sort_keys"`
	ObjectCap uint64         `json:"object_cap"`
	FrameCap  uint64         `json:"frame_cap"`
	Type      string         `json:"type,omitempty"`
	SQL       bool           `json:"sql,omitempty"`
}

type TablePutRequest struct {
	Name string `json:"name"`
}

type BranchPostRequest struct {
	Name   string `json:"name"`
	Commit string `json:"commit"`
}

type BranchMergeRequest struct {
	At string `json:"at"`
}

type CompactRequest struct {
	ObjectIDs []uuid.UUID `super:"object_ids"`
}

type DeleteRequest struct {
	ObjectIDs []string `super:"object_ids"`
	Where     string   `super:"where"`
}

type CommitMessage struct {
	Author string `super:"author"`
	Body   string `super:"body"`
	Meta   string `super:"meta"`
}

type CommitResponse struct {
	Commit   uuid.UUID `super:"commit"`
	Warnings []string  `super:"warnings"`
}

type EventBranchCommit struct {
	CommitID uuid.UUID `super:"commit_id"`
	TableID  uuid.UUID `super:"table_id"`
	Branch   string    `super:"branch"`
	Parent   string    `super:"parent"`
}

type EventTable struct {
	TableID uuid.UUID `super:"table_id"`
}

type EventBranch struct {
	TableID uuid.UUID `super:"table_id"`
	Branch  string    `super:"branch"`
}

type QueryRequest struct {
	Query string `json:"query"`
	// Args, if not nil, are the strings of the query's args constant.
	// It's not omitempty since an empty Args declares args as [].
	Args []string `json:"args"`
	// Packages, if not nil, are the packages the query imports, which a
	// client locates and sends with the query.
	Packages []QueryPackage `json:"packages,omitempty"`
}

// QueryPackage is a package imported by a query.
type QueryPackage struct {
	Name    string `json:"name"`
	Version string `json:"version"`
	// Imports are the positions of the import declarations of the
	// package in the text of the query as linked (see parser.Link).
	Imports []int              `json:"imports"`
	Files   []QueryPackageFile `json:"files"`
}

type QueryPackageFile struct {
	Name string `json:"name"`
	Text string `json:"text"`
}

// NewQueryPackages returns the packages linked into a.
func NewQueryPackages(a *parser.AST) []QueryPackage {
	var out []QueryPackage
	for _, m := range a.Modules() {
		p := QueryPackage{
			Name:    m.Package.Name,
			Version: m.Package.Version,
			Imports: slices.Sorted(slices.Values(m.Imports)),
			Files:   []QueryPackageFile{},
		}
		for _, f := range m.Package.Files {
			// Only the text matters to the server, so the file is named
			// without revealing the client's directories.
			name := path.Base(filepath.ToSlash(f.Name))
			if rel, err := filepath.Rel(m.Package.Dir, f.Name); m.Package.Dir != "" && err == nil && filepath.IsLocal(rel) {
				name = filepath.ToSlash(rel)
			}
			p.Files = append(p.Files, QueryPackageFile{Name: name, Text: f.Text})
		}
		out = append(out, p)
	}
	return out
}

// Bundle returns a resolver for the packages in r.
func (r *QueryRequest) Bundle() *parser.Bundle {
	b := &parser.Bundle{
		Packages: make(map[string]*parser.Package),
		Paths:    make(map[int]*parser.Package),
	}
	for _, p := range r.Packages {
		pkg := &parser.Package{ID: p.Name, Name: p.Name, Version: p.Version}
		for _, f := range p.Files {
			pkg.Files = append(pkg.Files, parser.PackageFile{Name: path.Join(p.Name, f.Name), Text: f.Text})
		}
		b.Packages[p.Name] = pkg
		for _, pos := range p.Imports {
			b.Paths[pos] = pkg
		}
	}
	return b
}

type QueryChannelSet struct {
	Channel string `json:"channel" super:"channel"`
}

type QueryChannelEnd struct {
	Channel string `json:"channel" super:"channel"`
}

type QueryError struct {
	Error string `json:"error" super:"error"`
}

type QueryStats struct {
	StartTime  nano.Ts `json:"start_time" super:"start_time"`
	UpdateTime nano.Ts `json:"update_time" super:"update_time"`
	vio.Progress
}

type QueryWarning struct {
	Warning string `json:"warning" super:"warning"`
}

type VacateResponse struct {
	CommitIDs []uuid.UUID `super:"commit_ids"`
}

type VacuumResponse struct {
	ObjectIDs []uuid.UUID `super:"object_ids"`
}
