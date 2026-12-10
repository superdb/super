package parser_test

import (
	"fmt"
	"slices"
	"strings"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/superdb/super/compiler/ast"
	"github.com/superdb/super/compiler/parser"
	"github.com/superdb/super/compiler/srcfiles"
)

// testResolver resolves packages from a map of name to versions to script
// text.  A constraint matches a version it's a prefix of.
type testResolver struct {
	pkgs  map[string]map[string]string
	paths map[string]*parser.Package
	calls []string
}

func (r *testResolver) Resolve(name string, constraints []string) (*parser.Package, error) {
	r.calls = append(r.calls, fmt.Sprintf("%s%v", name, constraints))
	var best string
	for v := range r.pkgs[name] {
		if v > best && slices.IndexFunc(constraints, func(c string) bool { return !strings.HasPrefix(v, c) }) < 0 {
			best = v
		}
	}
	if best == "" {
		return nil, fmt.Errorf("no version of %s satisfies %v", name, constraints)
	}
	return &parser.Package{
		ID:      name + "@" + best,
		Name:    name,
		Version: best,
		Files:   []parser.PackageFile{{Name: name + "/src/main.spq", Text: r.pkgs[name][best]}},
	}, nil
}

func (r *testResolver) ResolvePath(imp *ast.ImportDecl, dir string, _ *parser.Package) (*parser.Package, error) {
	if pkg, ok := r.paths[dir+"|"+imp.Path]; ok {
		return pkg, nil
	}
	return nil, fmt.Errorf("no package at %s", imp.Path)
}

func link(t *testing.T, query string, r parser.Resolver) (*parser.AST, error) {
	t.Helper()
	a, err := parser.ParseText(query)
	require.NoError(t, err)
	return a, parser.Link(a, r)
}

func moduleNames(a *parser.AST) []string {
	var names []string
	for _, m := range a.Modules() {
		names = append(names, m.Package.ID)
	}
	return names
}

func TestLinkAppendsPackageFiles(t *testing.T) {
	r := &testResolver{pkgs: map[string]map[string]string{
		"geo":  {"1.0.0": "import util\nconst R = 6371\n"},
		"util": {"1.0.0": "fn twice(x): x*2"},
	}}
	a, err := link(t, "import geo\nvalues geo.R", r)
	require.NoError(t, err)
	assert.Equal(t, []string{"geo@1.0.0", "util@1.0.0"}, moduleNames(a))
	assert.Equal(t, "import geo\nvalues geo.R\nimport util\nconst R = 6371\nfn twice(x): x*2", a.Files().Text)
	geo := a.Modules()[0]
	require.Len(t, geo.Decls, 2)
	// Locations are relative to the files of a.
	r6371 := geo.Decls[1].(*ast.ConstDecl)
	assert.Equal(t, "R", a.Files().Text[r6371.Name.Pos():r6371.Name.End()+1])
	assert.Equal(t, "geo/src/main.spq", a.Files().FileOf(r6371.Pos()).Name)
	imp := a.Parsed()[0].(*ast.ScopeOp).Decls[0].(*ast.ImportDecl)
	assert.Same(t, geo, a.Module(imp))
	assert.Same(t, a.Modules()[1], a.Module(geo.Decls[0].(*ast.ImportDecl)))
}

func TestLinkNoImports(t *testing.T) {
	a, err := link(t, "values 1", &testResolver{})
	require.NoError(t, err)
	assert.Empty(t, a.Modules())
	assert.Equal(t, "values 1", a.Files().Text)
}

func TestLinkSelectsSharedVersion(t *testing.T) {
	r := &testResolver{pkgs: map[string]map[string]string{
		"a": {"1.0.0": "const V = 1", "2.0.0": "const V = 2"},
		"b": {"1.0.0": "import a@1"},
	}}
	a, err := link(t, "import a\nimport b\nvalues a.V", r)
	require.NoError(t, err)
	assert.Equal(t, []string{"a@1.0.0", "b@1.0.0"}, moduleNames(a))
	assert.Equal(t, "import a\nimport b\nvalues a.V\nconst V = 1\nimport a@1", a.Files().Text)
}

func TestLinkNoSharedVersion(t *testing.T) {
	r := &testResolver{pkgs: map[string]map[string]string{
		"a": {"1.0.0": "", "2.0.0": ""},
		"b": {"1.0.0": "import a@1"},
	}}
	_, err := link(t, "import a@2\nimport b\nvalues 1", r)
	require.Error(t, err)
	assert.Contains(t, err.Error(), "no version of a satisfies [2 1]")
	assert.Contains(t, err.Error(), "b/src/main.spq")
}

func TestLinkCycle(t *testing.T) {
	r := &testResolver{pkgs: map[string]map[string]string{
		"a": {"1.0.0": "import b"},
		"b": {"1.0.0": "import a"},
	}}
	_, err := link(t, "import a\nvalues 1", r)
	assert.EqualError(t, err, "import cycle: a -> b -> a")
}

func TestLinkParseErrorInPackage(t *testing.T) {
	r := &testResolver{pkgs: map[string]map[string]string{
		"a": {"1.0.0": "const X = 1\nvalues 2\n"},
	}}
	_, err := link(t, "import a\nvalues 1", r)
	require.Error(t, err)
	assert.Contains(t, err.Error(), "package scripts may contain only declarations in a/src/main.spq at line 2, column 1")
}

func TestLinkPathImport(t *testing.T) {
	local := &parser.Package{ID: "/x/geo", Name: "geo", Files: []parser.PackageFile{{Name: "/x/geo/src/a.spq", Text: "const A = 1"}}}
	r := &testResolver{
		pkgs:  map[string]map[string]string{"geo": {"1.0.0": ""}},
		paths: map[string]*parser.Package{"|../geo": local, "|../x/geo": local},
	}
	a, err := link(t, `import "../geo" as g; import "../x/geo"
values g.A`, r)
	require.NoError(t, err)
	assert.Equal(t, []string{"/x/geo"}, moduleNames(a))
	_, err = link(t, `import "../geo"
import geo
values 1`, r)
	require.Error(t, err)
	assert.Contains(t, err.Error(), `package "geo" is imported both by name and from /x/geo`)
}

func TestLinkPathImportDir(t *testing.T) {
	var dirs []string
	r := &dirResolver{dirs: &dirs}
	a, err := parser.ParseFiles([]srcfiles.Input{
		&srcfiles.PlainInput{Name: "lib/defs.spq", Text: `import "./a"`},
		&srcfiles.PlainInput{Text: "values 1"},
	})
	require.NoError(t, err)
	require.NoError(t, parser.Link(a, r))
	assert.Equal(t, []string{"lib", "/pkgs/a/src"}, dirs)
}

type dirResolver struct {
	dirs *[]string
}

func (*dirResolver) Resolve(string, []string) (*parser.Package, error) {
	return nil, fmt.Errorf("unexpected")
}

func (r *dirResolver) ResolvePath(imp *ast.ImportDecl, dir string, _ *parser.Package) (*parser.Package, error) {
	*r.dirs = append(*r.dirs, dir)
	name := strings.TrimPrefix(imp.Path, "./")
	text := ""
	if name == "a" {
		text = `import "./b"`
	}
	return &parser.Package{
		ID:    name,
		Name:  name,
		Files: []parser.PackageFile{{Name: "/pkgs/" + name + "/src/main.spq", Text: text}},
	}, nil
}

func TestLinkBundle(t *testing.T) {
	r := &testResolver{pkgs: map[string]map[string]string{
		"a": {"1.0.0": "const V = 1", "2.0.0": "const V = 2"},
		"b": {"1.0.0": "import a@1\nimport \"./c\""},
	}}
	r.paths = map[string]*parser.Package{"b/src|./c": {ID: "c", Name: "c", Files: []parser.PackageFile{{Name: "c.spq", Text: "const C = 3"}}}}
	const query = "import a\nimport b\nvalues a.V"
	a, err := link(t, query, r)
	require.NoError(t, err)
	b, err := link(t, query, parser.NewBundle(a))
	require.NoError(t, err)
	assert.Equal(t, a.Files().Text, b.Files().Text)
	assert.Equal(t, moduleNames(a), moduleNames(b))
}
