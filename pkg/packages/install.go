package packages

import (
	"cmp"
	"context"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"github.com/superdb/super/compiler/parser"
	"github.com/superdb/super/pkg/nano"
)

// Installer installs packages in a cache.
type Installer struct {
	Cache   *Cache
	Fetcher *Fetcher
	// Check, if not nil, validates a package before it's installed.
	Check func(pkg *parser.Package) error
}

type GetOptions struct {
	// Update allows replacing an installed version.
	Update bool
	// Link installs a local package in place, without copying it.
	Link bool
	// As, if not empty, overrides the package name in its manifest.
	As string
}

// Get installs the package at source and returns its index entry.
func (in *Installer) Get(ctx context.Context, source string, opts GetOptions) (*Entry, error) {
	src, err := ParseSource(source)
	if err != nil {
		return nil, err
	}
	if opts.As != "" && !ValidName(opts.As) {
		return nil, invalidNameError(opts.As)
	}
	if opts.Link && src.Kind != Local {
		return nil, fmt.Errorf("only a local package can be linked, not %s", src)
	}
	unlock, err := in.Cache.lock()
	if err != nil {
		return nil, err
	}
	defer unlock()
	ix, err := in.Cache.LoadIndex()
	if err != nil {
		return nil, err
	}
	if opts.Link {
		return in.link(ix, src, opts)
	}
	return in.install(ctx, ix, src, opts)
}

// Update reinstalls the highest installed version of the package
// referenced by spec (e.g., geo or geo@1) from the source it was installed
// from.  Since the source may now provide a different version, Update may
// install a version alongside the one it updates.
func (in *Installer) Update(ctx context.Context, spec string) (*Entry, error) {
	name, c, err := ParseSpec(spec)
	if err != nil {
		return nil, err
	}
	ix, err := in.Cache.LoadIndex()
	if err != nil {
		return nil, err
	}
	e := ix.Lookup(name, c)
	if e == nil {
		return nil, fmt.Errorf("no installed package matches %s", spec)
	}
	return in.Get(ctx, e.Source, GetOptions{Update: true, Link: e.Linked, As: e.Name})
}

func (in *Installer) link(ix *Index, src *Source, opts GetOptions) (*Entry, error) {
	m, err := ReadManifest(src.Path)
	if err != nil {
		return nil, err
	}
	name := cmp.Or(opts.As, m.Name)
	if err := in.check(name, src.Path, ""); err != nil {
		return nil, err
	}
	e := Entry{
		Name:    name,
		Version: m.Version,
		Source:  src.String(),
		Path:    src.Path,
		Fetched: now(),
		Linked:  true,
	}
	if err := checkReplace(ix, e, opts.Update); err != nil {
		return nil, err
	}
	// Entries linking this name to the same directory for other versions
	// are stale since the directory now holds this version.
	var keep []Entry
	for _, old := range ix.Entries {
		if !(old.Linked && old.Name == e.Name && old.Path == e.Path) {
			keep = append(keep, old)
		}
	}
	ix.Entries = keep
	if err := in.replace(ix, e, ""); err != nil {
		return nil, err
	}
	return &e, nil
}

func (in *Installer) install(ctx context.Context, ix *Index, src *Source, opts GetOptions) (*Entry, error) {
	if err := os.MkdirAll(in.Cache.Dir, 0o755); err != nil {
		return nil, err
	}
	stage, err := os.MkdirTemp(in.Cache.Dir, ".stage-")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(stage)
	var sha, label string
	if src.Kind == Local {
		label = src.Path
		if _, err := ReadManifest(src.Path); err != nil {
			return nil, err
		}
		if err := copyTree(src.Path, stage, in.Cache.Dir); err != nil {
			return nil, err
		}
	} else {
		label = src.String()
		fetcher := in.Fetcher
		if fetcher == nil {
			fetcher = NewFetcher()
		}
		if sha, err = fetcher.Fetch(ctx, src, stage); err != nil {
			return nil, err
		}
	}
	m, err := ReadManifest(stage)
	if err != nil {
		return nil, relabel(err, stage, label)
	}
	name := cmp.Or(opts.As, m.Name)
	if err := in.check(name, stage, stage); err != nil {
		return nil, relabel(err, stage, label)
	}
	e := Entry{
		Name:    name,
		Version: m.Version,
		Source:  src.String(),
		Path:    in.Cache.packageDir(name, m.Version),
		SHA:     sha,
		Fetched: now(),
	}
	if err := checkReplace(ix, e, opts.Update); err != nil {
		return nil, err
	}
	if err := in.replace(ix, e, stage); err != nil {
		return nil, err
	}
	return &e, nil
}

func now() nano.Ts {
	return nano.Now().Trunc(nano.Second)
}

// relabel replaces dir, with or without its symbolic links resolved, with
// label in the message of err.
func relabel(err error, dir, label string) error {
	dirs := []string{dir}
	if real, rerr := filepath.EvalSymlinks(dir); rerr == nil && real != dir {
		dirs = append(dirs, real)
	}
	// Replace the longer first since the other may be part of it.
	slices.SortFunc(dirs, func(a, b string) int { return len(b) - len(a) })
	msg := err.Error()
	for _, d := range dirs {
		msg = strings.ReplaceAll(msg, d, label)
	}
	if msg == err.Error() {
		return err
	}
	return &relabeledError{msg, err}
}

type relabeledError struct {
	msg string
	err error
}

func (r *relabeledError) Error() string { return r.msg }
func (r *relabeledError) Unwrap() error { return r.err }

// check calls in.Check for the package in dir, which is to be installed as
// name.  Path imports in the package must stay within root unless it's
// empty.
func (in *Installer) check(name, dir, root string) error {
	if root != "" {
		var err error
		if root, err = filepath.EvalSymlinks(root); err != nil {
			return err
		}
	}
	pkg, err := loadPackage(dir, root)
	if err != nil {
		return err
	}
	pkg.Name = name
	if in.Check == nil {
		return nil
	}
	return in.Check(pkg)
}

func checkReplace(ix *Index, e Entry, update bool) error {
	if i := ix.find(e.Name, e.Version); i >= 0 && !update {
		old := ix.Entries[i]
		return fmt.Errorf("%s is already installed from %s (use -u to replace it)", old.String(), old.Source)
	}
	return nil
}

// replace installs e in ix, moving the package from stage to e.Path if
// stage isn't empty, and removes the cached copy of any entry e replaces.
func (in *Installer) replace(ix *Index, e Entry, stage string) error {
	// A copy elsewhere is removed once the index no longer refers to it.
	var oldPath string
	if i := ix.find(e.Name, e.Version); i >= 0 && !ix.Entries[i].Linked && ix.Entries[i].Path != e.Path {
		oldPath = ix.Entries[i].Path
	}
	if stage != "" {
		// A directory may remain at e.Path without an index entry if
		// an earlier install failed, so check the file system.
		var trash string
		if _, err := os.Stat(e.Path); err == nil {
			trash = stage + ".old"
			if err := os.Rename(e.Path, trash); err != nil {
				return err
			}
		}
		if err := moveDir(stage, e.Path); err != nil {
			if trash != "" {
				os.Rename(trash, e.Path)
			}
			return err
		}
		if trash != "" {
			defer os.RemoveAll(trash)
		}
	}
	ix.put(e)
	if err := in.Cache.SaveIndex(ix); err != nil {
		return err
	}
	if oldPath != "" {
		return in.removeCopy(oldPath)
	}
	return nil
}

// rename is a variable so tests can make it fail.
var rename = os.Rename

func moveDir(src, dst string) error {
	if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
		return err
	}
	return rename(src, dst)
}

// Remove uninstalls the versions of a package referenced by spec (e.g., geo
// for all versions or geo@1.2.3 for one) and returns their entries.  The
// directory of a linked package isn't removed.
func (in *Installer) Remove(spec string) ([]Entry, error) {
	name, c, err := ParseSpec(spec)
	if err != nil {
		return nil, err
	}
	unlock, err := in.Cache.lock()
	if err != nil {
		return nil, err
	}
	defer unlock()
	ix, err := in.Cache.LoadIndex()
	if err != nil {
		return nil, err
	}
	entries := ix.Select(name, c)
	if len(entries) == 0 {
		return nil, fmt.Errorf("no installed package matches %s", spec)
	}
	for _, e := range entries {
		ix.remove(e.Name, e.Version)
	}
	if err := in.Cache.SaveIndex(ix); err != nil {
		return nil, err
	}
	for _, e := range entries {
		if !e.Linked {
			if err := in.removeCopy(e.Path); err != nil {
				return nil, err
			}
		}
	}
	// Remove the name directory if it's now empty.
	os.Remove(filepath.Join(in.Cache.Dir, name))
	return entries, nil
}

// removeCopy removes dir, which must be in the cache.
func (in *Installer) removeCopy(dir string) error {
	rel, err := filepath.Rel(in.Cache.Dir, dir)
	if err != nil || rel == "." || !filepath.IsLocal(rel) {
		return fmt.Errorf("refusing to remove %s, which is outside the package cache %s", dir, in.Cache.Dir)
	}
	return os.RemoveAll(dir)
}

// copyTree copies the regular files and directories in src to dst, which
// must exist, skipping .git directories, the directory skip (e.g., the
// cache when it's in src), and other kinds of files, such as symbolic links.
// Symbolic links in the paths of src and skip are followed.
func copyTree(src, dst, skip string) error {
	src, err := filepath.EvalSymlinks(src)
	if err != nil {
		return err
	}
	if s, err := filepath.EvalSymlinks(skip); err == nil {
		skip = s
	}
	return filepath.WalkDir(src, func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		rel, err := filepath.Rel(src, p)
		if err != nil {
			return err
		}
		switch {
		case d.IsDir():
			if d.Name() == ".git" || p == skip {
				return filepath.SkipDir
			}
			return os.MkdirAll(filepath.Join(dst, rel), 0o755)
		case d.Type().IsRegular():
			f, err := os.Open(p)
			if err != nil {
				return err
			}
			defer f.Close()
			return writeFile(filepath.Join(dst, rel), f)
		}
		return nil
	})
}
