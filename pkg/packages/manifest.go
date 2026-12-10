// Package packages implements SuperSQL packages: their manifests, the local
// package cache under $SUPER_HOME/packages, and fetching packages from local
// directories, GitHub repositories, and GitHub Gists.
package packages

import (
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"strings"

	"github.com/superdb/super"
	"github.com/superdb/super/sup"
)

// ManifestFile is the name of the manifest at the root of a package.
const ManifestFile = "package.sup"

// DefaultScripts is the pattern of the package's scripts when its manifest
// doesn't list them.
const DefaultScripts = "src/*.spq"

type Manifest struct {
	Name        string `super:"name"`
	Version     string `super:"version"`
	Description string `super:"description"`
	// Scripts are slash-separated paths relative to the package root.
	Scripts []string `super:"scripts"`
}

var nameRE = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*$`)

// ValidName reports whether name may name a package.  A package name is
// an identifier that the parser doesn't take as "this" or a literal so that
// a query may refer to its members as name.member.
func ValidName(name string) bool {
	return !reservedName(name) && nameRE.MatchString(name)
}

func reservedName(name string) bool {
	switch strings.ToLower(name) {
	case "true", "false", "null", "none", "missing":
		return true
	}
	return name == "this" || name == "NaN" || name == "Inf"
}

func invalidNameError(name string) error {
	if reservedName(name) {
		return fmt.Errorf("package name %q is reserved", name)
	}
	return fmt.Errorf("package name %q is not an identifier", name)
}

// ReadManifest reads and validates the manifest of the package in dir.
func ReadManifest(dir string) (*Manifest, error) {
	b, err := os.ReadFile(filepath.Join(dir, ManifestFile))
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil, fmt.Errorf("%s: no %s found (a package directory must contain one)", dir, ManifestFile)
		}
		return nil, err
	}
	m, err := ParseManifest(string(b))
	if err != nil {
		return nil, fmt.Errorf("%s: %w", filepath.Join(dir, ManifestFile), err)
	}
	return m, nil
}

// ParseManifest parses and validates the SUP text of a manifest.
func ParseManifest(text string) (*Manifest, error) {
	val, err := sup.ParseValue(super.NewContext(), text)
	if err != nil {
		return nil, err
	}
	if _, ok := super.TypeUnder(val.Type()).(*super.TypeRecord); !ok {
		return nil, errors.New("manifest must be a record")
	}
	var m Manifest
	if err := super.Unmarshal(val, &m); err != nil {
		return nil, fmt.Errorf("malformed manifest: %w", err)
	}
	if err := m.validate(); err != nil {
		return nil, err
	}
	return &m, nil
}

func (m *Manifest) validate() error {
	if m.Name == "" {
		return errors.New("manifest has no name")
	}
	if !ValidName(m.Name) {
		return invalidNameError(m.Name)
	}
	if m.Version == "" {
		return errors.New("manifest has no version")
	}
	if !ValidVersion(m.Version) {
		return fmt.Errorf("package version %q is not of the form MAJOR.MINOR.PATCH", m.Version)
	}
	for _, s := range m.Scripts {
		if !localSlashPath(s) {
			return fmt.Errorf("script path %q must be a relative path within the package", s)
		}
	}
	return nil
}

// localSlashPath reports whether p is a slash-separated relative path that
// stays within its root.
func localSlashPath(p string) bool {
	return p != "" && !strings.Contains(p, `\`) && filepath.IsLocal(filepath.FromSlash(p)) && path.Clean(p) == p
}

// ScriptPaths returns the paths of the scripts of the package in dir in the
// order they're compiled: the order listed in the manifest or, if it lists
// none, the lexical order of the files matching DefaultScripts.  It is an
// error if a script doesn't exist or the package has no scripts.
func (m *Manifest) ScriptPaths(dir string) ([]string, error) {
	var paths []string
	if len(m.Scripts) == 0 {
		// Rather than glob DefaultScripts, which would treat
		// metacharacters in dir as a pattern, read src.
		srcDir := filepath.Join(dir, "src")
		entries, err := os.ReadDir(srcDir)
		if err != nil && !errors.Is(err, fs.ErrNotExist) {
			return nil, err
		}
		for _, e := range entries {
			if strings.HasSuffix(e.Name(), ".spq") {
				paths = append(paths, filepath.Join(srcDir, e.Name()))
			}
		}
	} else {
		for _, s := range m.Scripts {
			paths = append(paths, filepath.Join(dir, filepath.FromSlash(s)))
		}
	}
	if len(paths) == 0 {
		return nil, fmt.Errorf("package %s has no scripts (expected %s or a scripts list in %s)", m.Name, DefaultScripts, ManifestFile)
	}
	for _, p := range paths {
		info, err := os.Stat(p)
		if err != nil {
			return nil, fmt.Errorf("package %s: %w", m.Name, err)
		}
		if !info.Mode().IsRegular() {
			return nil, fmt.Errorf("package %s: script %s is not a regular file", m.Name, p)
		}
	}
	return paths, nil
}
