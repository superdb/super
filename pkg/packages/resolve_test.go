package packages

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/superdb/super/compiler/ast"
)

func installVersions(t *testing.T, in *Installer, name string, versions ...string) {
	t.Helper()
	for _, v := range versions {
		src := t.TempDir()
		writeFiles(t, src, map[string]string{
			"package.sup": `{name:"` + name + `",version:"` + v + `"}`,
			"src/a.spq":   "const V = '" + v + "'",
		})
		_, err := in.Get(context.Background(), src, GetOptions{})
		require.NoError(t, err)
	}
}

func TestResolve(t *testing.T) {
	in := newInstaller(t)
	installVersions(t, in, "geo", "1.0.0", "1.2.0", "2.0.0")
	r := &Resolver{Cache: in.Cache}
	for _, c := range []struct {
		constraints []string
		version     string
	}{
		{nil, "2.0.0"},
		{[]string{""}, "2.0.0"},
		{[]string{"1"}, "1.2.0"},
		{[]string{"1", "1.0"}, "1.0.0"},
		{[]string{"", "2.0.0"}, "2.0.0"},
	} {
		pkg, err := r.Resolve("geo", c.constraints)
		require.NoError(t, err)
		assert.Equal(t, c.version, pkg.Version, "constraints %v", c.constraints)
		assert.Equal(t, "geo@"+c.version, pkg.ID)
		require.Len(t, pkg.Files, 1)
		assert.Equal(t, "const V = '"+c.version+"'", pkg.Files[0].Text)
		assert.Equal(t, filepath.Join(in.Cache.Dir, "geo", c.version, "src", "a.spq"), pkg.Files[0].Name)
	}
	_, err := r.Resolve("geo", []string{"1", "2"})
	assert.EqualError(t, err, `no installed version of package "geo" (1.0.0, 1.2.0, 2.0.0) satisfies imports of geo@1 and geo@2`)
	_, err = r.Resolve("nope", nil)
	assert.EqualError(t, err, `package "nope" is not installed (see super get)`)
}

func TestResolveConcurrent(t *testing.T) {
	in := newInstaller(t)
	installVersions(t, in, "geo", "1.0.0")
	r := &Resolver{Cache: in.Cache}
	var wg sync.WaitGroup
	for range 2 {
		wg.Go(func() {
			_, err := r.Resolve("geo", nil)
			assert.NoError(t, err)
		})
	}
	wg.Wait()
}

func TestResolveInstalledAs(t *testing.T) {
	in := newInstaller(t)
	src := t.TempDir()
	writeFiles(t, src, map[string]string{
		"package.sup": `{name:"geo",version:"1.0.0"}`,
		"src/a.spq":   "",
	})
	_, err := in.Get(context.Background(), src, GetOptions{As: "g", Link: true})
	require.NoError(t, err)
	pkg, err := (&Resolver{Cache: in.Cache}).Resolve("g", nil)
	require.NoError(t, err)
	assert.Equal(t, "g", pkg.Name)
	// A linked package isn't confined.
	assert.Empty(t, pkg.Root)
}

func TestResolvePathStaysInInstalledPackage(t *testing.T) {
	in := newInstaller(t)
	src := t.TempDir()
	writeFiles(t, src, map[string]string{
		"package.sup":     `{name:"geo",version:"1.0.0"}`,
		"src/a.spq":       `import "../sub"`,
		"sub/package.sup": `{name:"sub",version:"1.0.0"}`,
		"sub/src/b.spq":   "",
	})
	_, err := in.Get(context.Background(), src, GetOptions{})
	require.NoError(t, err)
	r := &Resolver{Cache: in.Cache}
	geo, err := r.Resolve("geo", nil)
	require.NoError(t, err)
	assert.NotEmpty(t, geo.Root)
	dir := filepath.Join(in.Cache.Dir, "geo", "1.0.0", "src")
	sub, err := r.ResolvePath(&ast.ImportDecl{Path: "../sub"}, dir, geo)
	require.NoError(t, err)
	assert.Equal(t, "sub", sub.Name)
	assert.Equal(t, geo.Root, sub.Root)
	_, err = r.ResolvePath(&ast.ImportDecl{Path: "../../../other"}, dir, geo)
	assert.EqualError(t, err, `import "../../../other" is outside package geo`)
	_, err = r.ResolvePath(&ast.ImportDecl{Path: src}, dir, geo)
	assert.EqualError(t, err, fmt.Sprintf("import %q is outside package geo", src))
}

func TestResolvePathMissingUnderSymlink(t *testing.T) {
	link := filepath.Join(t.TempDir(), "link")
	require.NoError(t, os.Symlink(t.TempDir(), link))
	in := &Installer{Cache: &Cache{Dir: filepath.Join(link, "packages")}}
	src := t.TempDir()
	writeFiles(t, src, map[string]string{
		"package.sup": `{name:"geo",version:"1.0.0"}`,
		"src/a.spq":   "",
	})
	_, err := in.Get(context.Background(), src, GetOptions{})
	require.NoError(t, err)
	r := &Resolver{Cache: in.Cache}
	geo, err := r.Resolve("geo", nil)
	require.NoError(t, err)
	dir := filepath.Join(in.Cache.Dir, "geo", "1.0.0", "src")
	_, err = r.ResolvePath(&ast.ImportDecl{Path: "../nope"}, dir, geo)
	assert.ErrorContains(t, err, "no package.sup found")
}
