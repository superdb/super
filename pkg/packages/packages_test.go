package packages

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/rand"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"sync"
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/superdb/super/compiler/ast"
	"github.com/superdb/super/compiler/parser"
)

func TestVersions(t *testing.T) {
	for _, v := range []string{"0.0.0", "1.2.3", "10.20.30"} {
		assert.True(t, ValidVersion(v), v)
	}
	for _, v := range []string{"", "1", "1.2", "1.2.3.4", "01.2.3", "1.2.-3", "1.2.+3", "1.2.3-rc1", "v1.2.3", "1..3"} {
		assert.False(t, ValidVersion(v), v)
	}
	assert.Equal(t, -1, CompareVersions("1.2.3", "1.10.0"))
	assert.Equal(t, 0, CompareVersions("1.2.3", "1.2.3"))
	assert.Equal(t, 1, CompareVersions("2.0.0", "1.99.99"))
}

func TestConstraints(t *testing.T) {
	cases := []struct {
		constraint string
		version    string
		match      bool
	}{
		{"", "1.2.3", true},
		{"1", "1.2.3", true},
		{"1", "2.0.0", false},
		{"1.2", "1.2.9", true},
		{"1.2", "1.3.0", false},
		{"1.2.3", "1.2.3", true},
		{"1.2.3", "1.2.4", false},
	}
	for _, c := range cases {
		con, err := ParseConstraint(c.constraint)
		require.NoError(t, err)
		assert.Equal(t, c.match, con.Match(c.version), "%s matching %s", c.constraint, c.version)
	}
	_, err := ParseConstraint("1.x")
	assert.Error(t, err)
	name, con, err := ParseSpec("geo@1.2")
	require.NoError(t, err)
	assert.Equal(t, "geo", name)
	assert.Equal(t, "1.2", con.String())
	for _, bad := range []string{"geo@", "1geo", "geo-x@1", "geo@1.2.3.4"} {
		_, _, err := ParseSpec(bad)
		assert.Error(t, err, bad)
	}
}

func TestParseManifest(t *testing.T) {
	m, err := ParseManifest(`{name:"geo",version:"1.2.3",description:"geometry",scripts:["a.spq","lib/b.spq"],demo:{tables:[]}}`)
	require.NoError(t, err)
	assert.Equal(t, &Manifest{Name: "geo", Version: "1.2.3", Description: "geometry", Scripts: []string{"a.spq", "lib/b.spq"}}, m)
	for text, msg := range map[string]string{
		`1`:                             "manifest must be a record",
		`{version:"1.0.0"}`:             "manifest has no name",
		`{name:"a-b",version:"1.0.0"}`:  `package name "a-b" is not an identifier`,
		`{name:"this",version:"1.0.0"}`: `package name "this" is reserved`,
		`{name:"Null",version:"1.0.0"}`: `package name "Null" is reserved`,
		`{name:"NaN",version:"1.0.0"}`:  `package name "NaN" is reserved`,
		`{name:"geo"}`:                  "manifest has no version",
		`{name:"geo",version:"1.0"}`:    `package version "1.0" is not of the form MAJOR.MINOR.PATCH`,
		`{name:"geo",version:"1.0.0",scripts:["../x.spq"]}`:  `script path "../x.spq" must be a relative path within the package`,
		`{name:"geo",version:"1.0.0",scripts:["/x.spq"]}`:    `script path "/x.spq" must be a relative path within the package`,
		`{name:"geo",version:"1.0.0",scripts:["a/./b.spq"]}`: `script path "a/./b.spq" must be a relative path within the package`,
	} {
		_, err := ParseManifest(text)
		assert.EqualError(t, err, msg, text)
	}
}

func TestScriptPaths(t *testing.T) {
	dir := t.TempDir()
	writeFiles(t, dir, map[string]string{"src/b.spq": "", "src/a.spq": "", "x.spq": ""})
	m := &Manifest{Name: "geo"}
	paths, err := m.ScriptPaths(dir)
	require.NoError(t, err)
	assert.Equal(t, []string{filepath.Join(dir, "src", "a.spq"), filepath.Join(dir, "src", "b.spq")}, paths)
	m.Scripts = []string{"x.spq", "src/a.spq"}
	paths, err = m.ScriptPaths(dir)
	require.NoError(t, err)
	assert.Equal(t, []string{filepath.Join(dir, "x.spq"), filepath.Join(dir, "src", "a.spq")}, paths)
	m.Scripts = []string{"missing.spq"}
	_, err = m.ScriptPaths(dir)
	assert.Error(t, err)
	_, err = (&Manifest{Name: "geo"}).ScriptPaths(t.TempDir())
	assert.ErrorContains(t, err, "package geo has no scripts")
}

func TestParseSource(t *testing.T) {
	cases := map[string]Source{
		"github.com/o/r":                         {Kind: GitHub, Owner: "o", Repo: "r"},
		"https://github.com/o/r.git":             {Kind: GitHub, Owner: "o", Repo: "r"},
		"github.com/o/r/pkgs/geo@v1.0":           {Kind: GitHub, Owner: "o", Repo: "r", Subdir: "pkgs/geo", Ref: "v1.0"},
		"https://github.com/o/r/tree/main/a/b":   {Kind: GitHub, Owner: "o", Repo: "r", Subdir: "a/b", Ref: "main"},
		"gist.github.com/abc123":                 {Kind: Gist, GistID: "abc123"},
		"https://gist.github.com/user/abc123@ff": {Kind: Gist, GistID: "abc123", Ref: "ff"},
	}
	for s, expected := range cases {
		src, err := ParseSource(s)
		require.NoError(t, err, s)
		assert.Equal(t, expected, *src, s)
		again, err := ParseSource(src.String())
		require.NoError(t, err, src.String())
		assert.Equal(t, src, again)
	}
	src, err := ParseSource("./geo")
	require.NoError(t, err)
	wd, _ := os.Getwd()
	assert.Equal(t, &Source{Kind: Local, Path: filepath.Join(wd, "geo")}, src)
	for _, bad := range []string{"geo", "example.com/x", "github.com/o", "github.com/o/r@", "github.com/o/r/../x", "gist.github.com/a/b/c", "gist.github.com/xyz"} {
		_, err := ParseSource(bad)
		assert.Error(t, err, bad)
	}
}

func writeFiles(t *testing.T, dir string, files map[string]string) {
	t.Helper()
	for name, content := range files {
		p := filepath.Join(dir, filepath.FromSlash(name))
		require.NoError(t, os.MkdirAll(filepath.Dir(p), 0o755))
		require.NoError(t, os.WriteFile(p, []byte(content), 0o644))
	}
}

func readFile(t *testing.T, name string) string {
	t.Helper()
	b, err := os.ReadFile(name)
	require.NoError(t, err)
	return string(b)
}

func newInstaller(t *testing.T) *Installer {
	return &Installer{Cache: &Cache{Dir: filepath.Join(t.TempDir(), "packages")}}
}

func TestInstallLocal(t *testing.T) {
	ctx := context.Background()
	src := t.TempDir()
	writeFiles(t, src, map[string]string{
		"package.sup":     `{name:"geo",version:"1.0.0"}`,
		"src/geo.spq":     "const A = 1",
		".git/config":     "",
		"data/points.sup": "{x:1}",
	})
	in := newInstaller(t)
	e, err := in.Get(ctx, src, GetOptions{})
	require.NoError(t, err)
	assert.Equal(t, filepath.Join(in.Cache.Dir, "geo", "1.0.0"), e.Path)
	assert.Equal(t, "const A = 1", readFile(t, filepath.Join(e.Path, "src", "geo.spq")))
	assert.Equal(t, "{x:1}", readFile(t, filepath.Join(e.Path, "data", "points.sup")))
	assert.NoDirExists(t, filepath.Join(e.Path, ".git"))

	_, err = in.Get(ctx, src, GetOptions{})
	assert.ErrorContains(t, err, "geo@1.0.0 is already installed")

	writeFiles(t, src, map[string]string{"src/geo.spq": "const A = 2"})
	_, err = in.Get(ctx, src, GetOptions{Update: true})
	require.NoError(t, err)
	assert.Equal(t, "const A = 2", readFile(t, filepath.Join(e.Path, "src", "geo.spq")))

	writeFiles(t, src, map[string]string{"package.sup": `{name:"geo",version:"1.1.0"}`})
	_, err = in.Get(ctx, src, GetOptions{})
	require.NoError(t, err)
	_, err = in.Get(ctx, src, GetOptions{As: "g2"})
	require.NoError(t, err)

	ix, err := in.Cache.LoadIndex()
	require.NoError(t, err)
	var names []string
	for _, e := range ix.Entries {
		names = append(names, e.String())
	}
	assert.Equal(t, []string{"g2@1.1.0", "geo@1.0.0", "geo@1.1.0"}, names)
	c, _ := ParseConstraint("1.0")
	assert.Equal(t, "1.0.0", ix.Lookup("geo", c).Version)
	assert.Equal(t, "1.1.0", ix.Lookup("geo", Constraint{}).Version)
	c, _ = ParseConstraint("2")
	assert.Nil(t, ix.Lookup("geo", c))

	removed, err := in.Remove("geo@1.0.0")
	require.NoError(t, err)
	assert.Len(t, removed, 1)
	assert.NoDirExists(t, filepath.Join(in.Cache.Dir, "geo", "1.0.0"))
	assert.DirExists(t, filepath.Join(in.Cache.Dir, "geo", "1.1.0"))
	removed, err = in.Remove("geo")
	require.NoError(t, err)
	assert.Len(t, removed, 1)
	assert.NoDirExists(t, filepath.Join(in.Cache.Dir, "geo"))
	_, err = in.Remove("geo")
	assert.EqualError(t, err, "no installed package matches geo")
}

func TestInstallLink(t *testing.T) {
	ctx := context.Background()
	src := t.TempDir()
	writeFiles(t, src, map[string]string{
		"package.sup": `{name:"geo",version:"1.0.0"}`,
		"src/geo.spq": "const A = 1",
	})
	in := newInstaller(t)
	_, err := in.Get(ctx, src, GetOptions{})
	require.NoError(t, err)
	// Linking replaces the copy of the same version.
	e, err := in.Get(ctx, src, GetOptions{Link: true, Update: true})
	require.NoError(t, err)
	assert.True(t, e.Linked)
	assert.Equal(t, src, e.Path)
	assert.NoDirExists(t, filepath.Join(in.Cache.Dir, "geo", "1.0.0"))
	// Relinking after a version change replaces the stale entry.
	writeFiles(t, src, map[string]string{"package.sup": `{name:"geo",version:"1.1.0"}`})
	_, err = in.Get(ctx, src, GetOptions{Link: true})
	require.NoError(t, err)
	ix, err := in.Cache.LoadIndex()
	require.NoError(t, err)
	require.Len(t, ix.Entries, 1)
	assert.Equal(t, "geo@1.1.0", ix.Entries[0].String())
	// Removing a linked package leaves its directory.
	_, err = in.Remove("geo")
	require.NoError(t, err)
	assert.FileExists(t, filepath.Join(src, "src", "geo.spq"))

	_, err = in.Get(ctx, "github.com/o/r", GetOptions{Link: true})
	assert.EqualError(t, err, "only a local package can be linked, not github.com/o/r")
}

func TestInstallCheck(t *testing.T) {
	src := t.TempDir()
	writeFiles(t, src, map[string]string{
		"package.sup": `{name:"geo",version:"1.0.0"}`,
		"src/a.spq":   "",
		"src/b.spq":   "",
	})
	in := newInstaller(t)
	var names []string
	in.Check = func(pkg *parser.Package) error {
		for _, f := range pkg.Files {
			names = append(names, filepath.Base(f.Name))
		}
		return fmt.Errorf("error in %s: %w", pkg.Files[0].Name, os.ErrInvalid)
	}
	_, err := in.Get(context.Background(), src, GetOptions{})
	assert.ErrorIs(t, err, os.ErrInvalid)
	// The error names the source rather than the staging directory.
	assert.EqualError(t, err, "error in "+filepath.Join(src, "src", "a.spq")+": invalid argument")
	assert.Equal(t, []string{"a.spq", "b.spq"}, names)
	ix, err := in.Cache.LoadIndex()
	require.NoError(t, err)
	assert.Empty(t, ix.Entries)
	entries, err := os.ReadDir(in.Cache.Dir)
	require.NoError(t, err)
	require.Len(t, entries, 1, "staging directory not removed")
	assert.Equal(t, "index.lock", entries[0].Name())
}

func tarball(t *testing.T, files map[string]string) []byte {
	var b bytes.Buffer
	gz := gzip.NewWriter(&b)
	tw := tar.NewWriter(gz)
	for name, content := range files {
		require.NoError(t, tw.WriteHeader(&tar.Header{Name: name, Mode: 0o644, Size: int64(len(content)), Typeflag: tar.TypeReg}))
		_, err := tw.Write([]byte(content))
		require.NoError(t, err)
	}
	require.NoError(t, tw.WriteHeader(&tar.Header{Name: "o-r-abc/link", Linkname: "/etc/passwd", Typeflag: tar.TypeSymlink}))
	require.NoError(t, tw.Close())
	require.NoError(t, gz.Close())
	return b.Bytes()
}

func TestFetchGitHub(t *testing.T) {
	const sha = "0123456789abcdef0123456789abcdef01234567"
	archive := tarball(t, map[string]string{
		"o-r-0123456/README.md":            "",
		"o-r-0123456/pkgs/geo/package.sup": `{name:"geo",version:"2.0.0"}`,
		"o-r-0123456/pkgs/geo/src/geo.spq": "const A = 1",
	})
	var auth []string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		auth = append(auth, r.Header.Get("Authorization"))
		switch r.URL.Path {
		case "/repos/o/r/commits/v2":
			assert.Equal(t, "application/vnd.github.sha", r.Header.Get("Accept"))
			w.Write([]byte(sha))
		case "/repos/o/r/tarball/" + sha:
			w.Write(archive)
		default:
			w.WriteHeader(http.StatusNotFound)
			w.Write([]byte(`{"message":"Not Found"}`))
		}
	}))
	defer srv.Close()
	in := newInstaller(t)
	in.Fetcher = &Fetcher{APIURL: srv.URL, Token: "secret"}
	e, err := in.Get(context.Background(), "github.com/o/r/pkgs/geo@v2", GetOptions{})
	require.NoError(t, err)
	assert.Equal(t, Entry{
		Name:    "geo",
		Version: "2.0.0",
		Source:  "github.com/o/r/pkgs/geo@v2",
		Path:    filepath.Join(in.Cache.Dir, "geo", "2.0.0"),
		SHA:     sha,
		Fetched: e.Fetched,
	}, *e)
	assert.Equal(t, "const A = 1", readFile(t, filepath.Join(e.Path, "src", "geo.spq")))
	assert.NoFileExists(t, filepath.Join(e.Path, "link"))
	assert.Equal(t, []string{"Bearer secret", "Bearer secret"}, auth)

	_, err = in.Get(context.Background(), "github.com/o/missing", GetOptions{})
	assert.ErrorContains(t, err, "404 Not Found: Not Found")
}

func TestFetchGist(t *testing.T) {
	var g = map[string]any{
		"files": map[string]any{
			"package.sup": map[string]any{"filename": "package.sup", "content": `{name:"geo",version:"1.0.0",scripts:["geo.spq"]}`},
			"geo.spq":     map[string]any{"filename": "geo.spq", "truncated": true},
		},
		"history": []any{map[string]any{"version": "beef"}},
	}
	var srv *httptest.Server
	srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/gists/abc":
			g["files"].(map[string]any)["geo.spq"].(map[string]any)["raw_url"] = srv.URL + "/raw/geo.spq"
			json.NewEncoder(w).Encode(g)
		case "/raw/geo.spq":
			w.Write([]byte("const A = 1"))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()
	in := newInstaller(t)
	in.Fetcher = &Fetcher{APIURL: srv.URL}
	e, err := in.Get(context.Background(), "gist.github.com/someone/abc", GetOptions{})
	require.NoError(t, err)
	assert.Equal(t, "beef", e.SHA)
	assert.Equal(t, "gist.github.com/abc", e.Source)
	assert.Equal(t, "const A = 1", readFile(t, filepath.Join(e.Path, "geo.spq")))

	g["files"].(map[string]any)["../evil"] = map[string]any{"filename": "../evil", "content": ""}
	_, err = in.Get(context.Background(), "gist.github.com/abc", GetOptions{Update: true})
	assert.ErrorContains(t, err, `invalid file name "../evil"`)
}

func TestExtractTarballTraversal(t *testing.T) {
	archive := tarball(t, map[string]string{"top/../../evil": "x"})
	err := extractTarball(bytes.NewReader(archive), "", t.TempDir())
	assert.Error(t, err)
}

func TestExtractTarballTooBig(t *testing.T) {
	big := make([]byte, 4096)
	_, err := rand.Read(big)
	require.NoError(t, err)
	// The file is skipped since it's not in a top-level directory, so
	// only the size of the download is checked.
	archive := tarball(t, map[string]string{"big": string(big)})
	maxFetchBytes = 1024
	defer func() { maxFetchBytes = 64 << 20 }()
	err = extractTarball(bytes.NewReader(archive), "", t.TempDir())
	assert.ErrorContains(t, err, "download exceeds 1024 bytes")
}

func TestScriptPathsGlobMetachars(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("Windows doesn't allow * or ? in file names")
	}
	dir := filepath.Join(t.TempDir(), "pkgs [old]*?")
	writeFiles(t, dir, map[string]string{"src/a.spq": "", "src/b.txt": ""})
	paths, err := (&Manifest{Name: "geo"}).ScriptPaths(dir)
	require.NoError(t, err)
	assert.Equal(t, []string{filepath.Join(dir, "src", "a.spq")}, paths)
}

func TestInstallReplaceRollback(t *testing.T) {
	ctx := context.Background()
	src := t.TempDir()
	writeFiles(t, src, map[string]string{
		"package.sup": `{name:"geo",version:"1.0.0"}`,
		"src/geo.spq": "const A = 1",
	})
	in := newInstaller(t)
	e, err := in.Get(ctx, src, GetOptions{})
	require.NoError(t, err)
	writeFiles(t, src, map[string]string{"src/geo.spq": "const A = 2"})
	rename = func(string, string) error { return os.ErrPermission }
	defer func() { rename = os.Rename }()
	_, err = in.Get(ctx, src, GetOptions{Update: true})
	assert.ErrorIs(t, err, os.ErrPermission)
	assert.Equal(t, "const A = 1", readFile(t, filepath.Join(e.Path, "src", "geo.spq")))
	ix, err := in.Cache.LoadIndex()
	require.NoError(t, err)
	assert.Len(t, ix.Entries, 1)
}

func TestInstallReplaceMissingCopy(t *testing.T) {
	ctx := context.Background()
	src := t.TempDir()
	writeFiles(t, src, map[string]string{
		"package.sup": `{name:"geo",version:"1.0.0"}`,
		"src/geo.spq": "const A = 1",
	})
	in := newInstaller(t)
	e, err := in.Get(ctx, src, GetOptions{})
	require.NoError(t, err)
	require.NoError(t, os.RemoveAll(e.Path))
	_, err = in.Get(ctx, src, GetOptions{Update: true})
	require.NoError(t, err)
	assert.Equal(t, "const A = 1", readFile(t, filepath.Join(e.Path, "src", "geo.spq")))
}

func TestInstallConcurrent(t *testing.T) {
	dir := newInstaller(t).Cache.Dir
	const n = 10
	var wg sync.WaitGroup
	for i := range n {
		src := t.TempDir()
		writeFiles(t, src, map[string]string{
			"package.sup": `{name:"p` + strconv.Itoa(i) + `",version:"1.0.0"}`,
			"src/a.spq":   "",
		})
		wg.Go(func() {
			in := &Installer{Cache: &Cache{Dir: dir}}
			_, err := in.Get(context.Background(), src, GetOptions{})
			assert.NoError(t, err)
		})
	}
	wg.Wait()
	ix, err := (&Cache{Dir: dir}).LoadIndex()
	require.NoError(t, err)
	assert.Len(t, ix.Entries, n)
}

func TestInstallErrorNamesSource(t *testing.T) {
	src := t.TempDir()
	writeFiles(t, src, map[string]string{
		"package.sup": `{name:"geo",version:"1.0.0"}`,
		"src/a.spq":   `import "../sub"`,
	})
	// Path imports resolve symbolic links, so the error names the
	// resolved staging directory.
	link := filepath.Join(t.TempDir(), "link")
	require.NoError(t, os.Symlink(t.TempDir(), link))
	in := &Installer{
		Cache: &Cache{Dir: filepath.Join(link, "packages")},
		Check: func(pkg *parser.Package) error {
			_, err := (&Resolver{}).ResolvePath(&ast.ImportDecl{Path: "../sub"}, filepath.Join(pkg.Dir, "src"), pkg)
			return err
		},
	}
	_, err := in.Get(context.Background(), src, GetOptions{})
	assert.EqualError(t, err, filepath.Join(src, "sub")+": no package.sup found (a package directory must contain one)")
}

func TestInstallSymlinkedSource(t *testing.T) {
	real := t.TempDir()
	writeFiles(t, real, map[string]string{
		"package.sup": `{name:"geo",version:"1.0.0"}`,
		"src/geo.spq": "const A = 1",
	})
	link := filepath.Join(t.TempDir(), "geo")
	require.NoError(t, os.Symlink(real, link))
	in := newInstaller(t)
	e, err := in.Get(context.Background(), link, GetOptions{})
	require.NoError(t, err)
	assert.Equal(t, link, e.Source)
	assert.Equal(t, "const A = 1", readFile(t, filepath.Join(e.Path, "src", "geo.spq")))
}

func TestInstallSkipsCacheInSource(t *testing.T) {
	// The cache is in the package's directory, reached through a symlink.
	real := t.TempDir()
	writeFiles(t, real, map[string]string{
		"package.sup": `{name:"geo",version:"1.0.0"}`,
		"src/geo.spq": "const A = 1",
	})
	link := filepath.Join(t.TempDir(), "geo")
	require.NoError(t, os.Symlink(real, link))
	in := &Installer{Cache: &Cache{Dir: filepath.Join(real, "home", "packages")}}
	_, err := in.Get(context.Background(), link, GetOptions{})
	require.NoError(t, err)
	assert.NoDirExists(t, filepath.Join(in.Cache.Dir, "geo", "1.0.0", "home", "packages"))
}

func TestLinkUnderTwoNames(t *testing.T) {
	ctx := context.Background()
	src := t.TempDir()
	writeFiles(t, src, map[string]string{
		"package.sup": `{name:"geo",version:"1.0.0"}`,
		"src/geo.spq": "const A = 1",
	})
	in := newInstaller(t)
	_, err := in.Get(ctx, src, GetOptions{Link: true})
	require.NoError(t, err)
	_, err = in.Get(ctx, src, GetOptions{Link: true, As: "g2"})
	require.NoError(t, err)
	ix, err := in.Cache.LoadIndex()
	require.NoError(t, err)
	require.Len(t, ix.Entries, 2)
	assert.Equal(t, "g2@1.0.0", ix.Entries[0].String())
	assert.Equal(t, "geo@1.0.0", ix.Entries[1].String())
}

func TestCacheRelocatable(t *testing.T) {
	ctx := context.Background()
	src := t.TempDir()
	writeFiles(t, src, map[string]string{
		"package.sup": `{name:"geo",version:"1.0.0"}`,
		"src/geo.spq": "const A = 1",
	})
	home := t.TempDir()
	in := &Installer{Cache: &Cache{Dir: filepath.Join(home, "old", "packages")}}
	_, err := in.Get(ctx, src, GetOptions{})
	require.NoError(t, err)
	_, err = in.Get(ctx, src, GetOptions{Link: true, As: "linked"})
	require.NoError(t, err)
	require.NoError(t, os.Rename(filepath.Join(home, "old"), filepath.Join(home, "new")))
	in.Cache.Dir = filepath.Join(home, "new", "packages")
	ix, err := in.Cache.LoadIndex()
	require.NoError(t, err)
	geo := ix.Lookup("geo", Constraint{})
	require.NotNil(t, geo)
	assert.Equal(t, filepath.Join(in.Cache.Dir, "geo", "1.0.0"), geo.Path)
	assert.Equal(t, src, ix.Lookup("linked", Constraint{}).Path)
	_, err = in.Remove("geo")
	require.NoError(t, err)
	assert.NoDirExists(t, geo.Path)
}

func TestLoadIndexSkipsReservedName(t *testing.T) {
	c := &Cache{Dir: t.TempDir()}
	writeFiles(t, c.Dir, map[string]string{"index.sup": `{name:"this",version:"1.0.0",source:"",path:"",sha:"",fetched:2026-01-01T00:00:00Z,linked:false}
{name:"geo",version:"1.0.0",source:"",path:"",sha:"",fetched:2026-01-01T00:00:00Z,linked:false}`})
	ix, err := c.LoadIndex()
	require.NoError(t, err)
	require.Len(t, ix.Entries, 1)
	assert.Equal(t, "geo", ix.Entries[0].Name)
}

func TestLoadIndexRejectsInvalidEntry(t *testing.T) {
	c := &Cache{Dir: t.TempDir()}
	writeFiles(t, c.Dir, map[string]string{"index.sup": `{name:"..",version:"1.0.0",source:"",path:"",sha:"",fetched:2026-01-01T00:00:00Z,linked:false}`})
	_, err := c.LoadIndex()
	assert.ErrorContains(t, err, `invalid entry for ".." version "1.0.0"`)
	in := &Installer{Cache: c}
	assert.Error(t, in.removeCopy(c.Dir))
}

func TestExtractTarballDuplicate(t *testing.T) {
	var b bytes.Buffer
	gz := gzip.NewWriter(&b)
	tw := tar.NewWriter(gz)
	for _, content := range []string{"first", "second"} {
		require.NoError(t, tw.WriteHeader(&tar.Header{Name: "top/a.spq", Mode: 0o644, Size: int64(len(content)), Typeflag: tar.TypeReg}))
		_, err := tw.Write([]byte(content))
		require.NoError(t, err)
	}
	require.NoError(t, tw.Close())
	require.NoError(t, gz.Close())
	dst := t.TempDir()
	require.NoError(t, extractTarball(&b, "", dst))
	assert.Equal(t, "second", readFile(t, filepath.Join(dst, "a.spq")))
}
