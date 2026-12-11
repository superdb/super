package packages

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"

	"github.com/superdb/super/compiler/ast"
	"github.com/superdb/super/compiler/parser"
)

// Resolver is a parser.Resolver for the packages installed in a cache.
type Resolver struct {
	// Cache is the cache or, if nil, the cache returned by OpenCache.
	Cache *Cache
	mu    sync.Mutex
	index *Index
}

var _ parser.Resolver = (*Resolver)(nil)

// Link links the packages a imports from the cache returned by OpenCache.
func Link(a *parser.AST) error {
	return parser.Link(a, &Resolver{})
}

func (r *Resolver) loadIndex() (*Index, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.index != nil {
		return r.index, nil
	}
	if r.Cache == nil {
		c, err := OpenCache()
		if err != nil {
			return nil, err
		}
		r.Cache = c
	}
	ix, err := r.Cache.LoadIndex()
	if err != nil {
		return nil, err
	}
	r.index = ix
	return ix, nil
}

func (r *Resolver) Resolve(name string, constraints []string) (*parser.Package, error) {
	ix, err := r.loadIndex()
	if err != nil {
		return nil, err
	}
	var cs []Constraint
	for _, s := range constraints {
		c, err := ParseConstraint(s)
		if err != nil {
			return nil, err
		}
		cs = append(cs, c)
	}
	best := ix.Lookup(name, cs...)
	if best == nil {
		var installed []string
		for _, e := range ix.Select(name, Constraint{}) {
			installed = append(installed, e.Version)
		}
		if len(installed) == 0 {
			return nil, fmt.Errorf("package %q is not installed (see super get)", name)
		}
		return nil, fmt.Errorf("no installed version of package %q (%s) satisfies %s", name, strings.Join(installed, ", "), describeConstraints(name, cs))
	}
	var root string
	if !best.Linked {
		// Path imports in an installed copy, which holds only regular
		// files, stay within the copy.
		root, err = filepath.EvalSymlinks(best.Path)
		if err != nil {
			return nil, err
		}
	}
	pkg, err := loadPackage(best.Path, root)
	if err != nil {
		return nil, err
	}
	// The package is named as installed, which differs from its
	// manifest's name if it was installed with "super get -as".
	pkg.ID = best.String()
	pkg.Name = best.Name
	pkg.Version = best.Version
	return pkg, nil
}

func describeConstraints(name string, cs []Constraint) string {
	var s []string
	for _, c := range cs {
		if c.String() != "" {
			s = append(s, name+"@"+c.String())
		}
	}
	return "imports of " + strings.Join(s, " and ")
}

func (r *Resolver) ResolvePath(imp *ast.ImportDecl, dir string, from *parser.Package) (*parser.Package, error) {
	path := filepath.FromSlash(imp.Path)
	if !filepath.IsAbs(path) {
		path = filepath.Join(dir, path)
	}
	path, err := filepath.Abs(path)
	if err != nil {
		return nil, err
	}
	path = evalSymlinks(path)
	var root string
	if from != nil && from.Root != "" {
		root = from.Root
		rel, err := filepath.Rel(root, path)
		if err != nil || (rel != "." && !filepath.IsLocal(rel)) {
			return nil, fmt.Errorf("import %q is outside package %s", imp.Path, from.Name)
		}
	}
	return loadPackage(path, root)
}

// evalSymlinks is filepath.EvalSymlinks for an absolute path that may not
// exist: it resolves the deepest ancestor of path that does.
func evalSymlinks(path string) string {
	var rest string
	for p := path; ; p = filepath.Dir(p) {
		if real, err := filepath.EvalSymlinks(p); err == nil {
			return filepath.Join(real, rest)
		}
		if filepath.Dir(p) == p {
			return path
		}
		rest = filepath.Join(filepath.Base(p), rest)
	}
}

// loadPackage reads the package in dir.
func loadPackage(dir, root string) (*parser.Package, error) {
	m, err := ReadManifest(dir)
	if err != nil {
		return nil, err
	}
	paths, err := m.ScriptPaths(dir)
	if err != nil {
		return nil, err
	}
	pkg := &parser.Package{
		ID:      dir,
		Name:    m.Name,
		Version: m.Version,
		Dir:     dir,
		Root:    root,
	}
	for _, p := range paths {
		b, err := os.ReadFile(p)
		if err != nil {
			return nil, err
		}
		pkg.Files = append(pkg.Files, parser.PackageFile{Name: p, Text: string(b)})
	}
	return pkg, nil
}
