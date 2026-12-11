package packages

import (
	"bytes"
	"cmp"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"slices"

	"github.com/superdb/super"
	pkgfs "github.com/superdb/super/pkg/fs"
	"github.com/superdb/super/pkg/nano"
	"github.com/superdb/super/sio/supio"
	"github.com/superdb/super/sup"
)

// HomeEnv is the environment variable that sets the SuperDB home directory.
const HomeEnv = "SUPER_HOME"

// HomeDir returns $SUPER_HOME or, if it's not set, ~/.super.
func HomeDir() (string, error) {
	if dir := os.Getenv(HomeEnv); dir != "" {
		return filepath.Abs(dir)
	}
	dir, err := os.UserHomeDir()
	if err != nil {
		return "", fmt.Errorf("cannot locate home directory (set %s): %w", HomeEnv, err)
	}
	return filepath.Join(dir, ".super"), nil
}

// Cache is the package cache in the packages directory of a SuperDB home
// directory.  The cache holds an index (index.sup) and a copy of each
// installed version of a package in name/version.
type Cache struct {
	Dir string
}

func OpenCache() (*Cache, error) {
	home, err := HomeDir()
	if err != nil {
		return nil, err
	}
	return &Cache{Dir: filepath.Join(home, "packages")}, nil
}

func (c *Cache) indexPath() string {
	return filepath.Join(c.Dir, "index.sup")
}

// lock locks the cache's index, which a process changes only while holding
// the lock, until unlock is called.
func (c *Cache) lock() (unlock func(), err error) {
	if err := os.MkdirAll(c.Dir, 0o755); err != nil {
		return nil, err
	}
	f, err := os.OpenFile(filepath.Join(c.Dir, "index.lock"), os.O_RDWR|os.O_CREATE, 0o644)
	if err != nil {
		return nil, err
	}
	if err := lockFile(f); err != nil {
		f.Close()
		return nil, err
	}
	// Closing the file releases the lock.
	return func() { f.Close() }, nil
}

func (c *Cache) packageDir(name, version string) string {
	return filepath.Join(c.Dir, name, version)
}

// Entry is an index entry for an installed version of a package.
type Entry struct {
	Name    string `super:"name"`
	Version string `super:"version"`
	// Source is the canonical form of the source the package was fetched
	// from (see Source.String).
	Source string `super:"source"`
	// Path is the package's directory: its copy in the cache or, if it's
	// linked, its source directory.  Only the path of a linked package is
	// stored in the index so that the cache may be moved.
	Path string `super:"path"`
	// SHA is the commit or revision fetched from a remote source.
	SHA     string  `super:"sha"`
	Fetched nano.Ts `super:"fetched"`
	Linked  bool    `super:"linked"`
}

func (e *Entry) String() string {
	return e.Name + "@" + e.Version
}

// Index lists the installed packages, ordered by name and then version.
type Index struct {
	Entries []Entry
}

// LoadIndex reads the cache's index.  A missing index is empty.
func (c *Cache) LoadIndex() (*Index, error) {
	b, err := os.ReadFile(c.indexPath())
	if errors.Is(err, os.ErrNotExist) {
		return &Index{}, nil
	}
	if err != nil {
		return nil, err
	}
	var ix Index
	r := supio.NewReader(super.NewContext(), bytes.NewReader(b))
	for {
		val, err := r.Read()
		if err != nil {
			return nil, fmt.Errorf("%s: %w", c.indexPath(), err)
		}
		if val == nil {
			break
		}
		var e Entry
		if err := super.Unmarshal(*val, &e); err != nil {
			return nil, fmt.Errorf("%s: %w", c.indexPath(), err)
		}
		if reservedName(e.Name) {
			// The name was reserved after the package was installed.
			continue
		}
		if !ValidName(e.Name) || !ValidVersion(e.Version) {
			return nil, fmt.Errorf("%s: invalid entry for %q version %q", c.indexPath(), e.Name, e.Version)
		}
		if !e.Linked {
			e.Path = c.packageDir(e.Name, e.Version)
		}
		ix.Entries = append(ix.Entries, e)
	}
	ix.sort()
	return &ix, nil
}

// SaveIndex writes ix to the cache's index, replacing it atomically.
func (c *Cache) SaveIndex(ix *Index) error {
	ix.sort()
	if err := os.MkdirAll(c.Dir, 0o755); err != nil {
		return err
	}
	sctx := super.NewContext()
	return pkgfs.ReplaceFile(c.indexPath(), 0o644, func(w io.Writer) error {
		for _, e := range ix.Entries {
			if !e.Linked {
				e.Path = ""
			}
			val, err := super.Marshal(sctx, e)
			if err != nil {
				return err
			}
			if _, err := io.WriteString(w, sup.FormatValue(val)+"\n"); err != nil {
				return err
			}
		}
		return nil
	})
}

func (ix *Index) sort() {
	slices.SortFunc(ix.Entries, func(a, b Entry) int {
		return cmp.Or(cmp.Compare(a.Name, b.Name), CompareVersions(a.Version, b.Version))
	})
}

// Lookup returns the entry for the highest installed version of name that
// satisfies every constraint in cs or nil if there's none.
func (ix *Index) Lookup(name string, cs ...Constraint) *Entry {
	var best *Entry
	for i := range ix.Entries {
		e := &ix.Entries[i]
		if e.Name == name && !slices.ContainsFunc(cs, func(c Constraint) bool { return !c.Match(e.Version) }) {
			if best == nil || CompareVersions(e.Version, best.Version) > 0 {
				best = e
			}
		}
	}
	return best
}

// Select returns the entries for the installed versions of name that
// satisfy c in version order.
func (ix *Index) Select(name string, c Constraint) []Entry {
	var out []Entry
	for _, e := range ix.Entries {
		if e.Name == name && c.Match(e.Version) {
			out = append(out, e)
		}
	}
	return out
}

func (ix *Index) find(name, version string) int {
	return slices.IndexFunc(ix.Entries, func(e Entry) bool {
		return e.Name == name && e.Version == version
	})
}

// put adds e to ix, replacing any entry for the same name and version.
func (ix *Index) put(e Entry) {
	if i := ix.find(e.Name, e.Version); i >= 0 {
		ix.Entries[i] = e
	} else {
		ix.Entries = append(ix.Entries, e)
	}
	ix.sort()
}

func (ix *Index) remove(name, version string) {
	if i := ix.find(name, version); i >= 0 {
		ix.Entries = slices.Delete(ix.Entries, i, i+1)
	}
}
