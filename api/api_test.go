package api

import (
	"path/filepath"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/superdb/super/compiler/parser"
)

func TestNewQueryPackagesFileNames(t *testing.T) {
	dir := t.TempDir()
	geo := &parser.Package{ID: dir, Name: "geo", Version: "1.0.0", Dir: dir, Files: []parser.PackageFile{
		{Name: filepath.Join(dir, "src", "a.spq"), Text: "const A = 1"},
		{Name: filepath.Join(dir, "lib", "a.spq"), Text: "const B = 2"},
	}}
	ast, err := parser.ParseText("import geo values geo.A")
	require.NoError(t, err)
	require.NoError(t, parser.Link(ast, &parser.Bundle{Packages: map[string]*parser.Package{"geo": geo}}))
	pkgs := NewQueryPackages(ast)
	require.Len(t, pkgs, 1)
	var names []string
	for _, f := range pkgs[0].Files {
		names = append(names, f.Name)
	}
	assert.Equal(t, []string{"src/a.spq", "lib/a.spq"}, names)
}
