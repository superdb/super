package parser

import (
	"errors"
	"fmt"
	"reflect"
	"slices"
	"strings"

	"github.com/superdb/super/compiler/ast"
	"github.com/superdb/super/compiler/srcfiles"
)

// Package is a package of declarations that a query may import.
type Package struct {
	// ID identifies the package uniquely among the packages a Resolver
	// returns (e.g., its name and version or its directory).
	ID      string
	Name    string
	Version string
	// Dir is the package's directory or, if the package isn't on the file
	// system (e.g., it was sent with a query), empty.
	Dir string
	// Root, if not empty, is the directory that the package's path
	// imports must stay within.
	Root  string
	Files []PackageFile
}

type PackageFile struct {
	Name string
	Text string
}

// Resolver locates the packages a query imports.
type Resolver interface {
	// Resolve returns the highest version of the named package that
	// satisfies every constraint, where a constraint is a version prefix
	// like "1" or "1.2" and the empty constraint is satisfied by any
	// version.
	Resolve(name string, constraints []string) (*Package, error)
	// ResolvePath returns the package imported by imp, whose path is
	// relative to dir, the directory of the importing file (or, if
	// empty, the current directory), from the package from (or, if nil,
	// from the query).
	ResolvePath(imp *ast.ImportDecl, dir string, from *Package) (*Package, error)
}

// Module is a package linked into a query.
type Module struct {
	Package *Package
	Decls   []ast.Decl
	// Imports are the positions of the import declarations of the module.
	Imports []int
}

// maxLinkPasses bounds the passes over a query's imports, each of which
// starts over after narrowing the version of a package.
const maxLinkPasses = 100

// Link loads the packages imported by the query of a and, transitively, by
// those packages, using r to locate them.  The text of each package's
// scripts is appended to a's source files so errors in the scripts are
// reported in terms of their files.  If a query or package imports a
// package by name more than once, the version used must satisfy each
// import's version constraint.  Link is deterministic: given the same
// packages, it appends the same text to a's files in the same order.
func Link(a *AST, r Resolver) error {
	imports := findImports(a.seq)
	if len(imports) == 0 {
		return nil
	}
	var known map[string][]string
	for range maxLinkPasses {
		l := &linker{
			resolver:    r,
			files:       &srcfiles.List{Text: a.files.Text, Files: slices.Clone(a.files.Files)},
			known:       known,
			constraints: make(map[string][]string),
			byName:      make(map[string]*Module),
			byPos:       make(map[int]*Module),
			deps:        make(map[*Module][]*Module),
			byPath:      make(map[*Module]bool),
		}
		restart, err := l.link(imports)
		if err != nil {
			return err
		}
		if !restart {
			if err := l.checkCycles(); err != nil {
				return err
			}
			a.files.Text, a.files.Files = l.files.Text, l.files.Files
			a.modules, a.imports = l.modules, l.byPos
			return nil
		}
		// Start over knowing the constraints seen in this pass, which
		// include one that excludes a version loaded in this pass.
		// Constraints seen only in earlier passes are dropped since they
		// may come from versions no longer selected.
		known = l.constraints
	}
	return errors.New("cannot select package versions that satisfy every import")
}

type linker struct {
	resolver Resolver
	files    *srcfiles.List
	// known holds the version constraints on each package seen in the
	// previous pass, while constraints holds those seen in this pass.
	known       map[string][]string
	constraints map[string][]string
	modules     []*Module
	byName      map[string]*Module
	byPos       map[int]*Module
	deps        map[*Module][]*Module
	byPath      map[*Module]bool
}

type pendingImport struct {
	decl *ast.ImportDecl
	from *Module
}

func (l *linker) link(imports []*ast.ImportDecl) (bool, error) {
	var queue []pendingImport
	for _, imp := range imports {
		queue = append(queue, pendingImport{imp, nil})
	}
	for len(queue) > 0 {
		imp, from := queue[0].decl, queue[0].from
		queue = queue[1:]
		m, restart, err := l.resolve(imp, from)
		if restart || err != nil {
			return restart, err
		}
		l.byPos[imp.Pos()] = m
		m.Imports = append(m.Imports, imp.Pos())
		if from != nil {
			l.deps[from] = append(l.deps[from], m)
		}
		if slices.Contains(l.modules, m) {
			continue
		}
		if err := l.load(m); err != nil {
			return false, err
		}
		for _, next := range findImports(m.Decls) {
			queue = append(queue, pendingImport{next, m})
		}
	}
	return false, nil
}

// resolve returns the module imp imports or, if the version of an already
// resolved package must change, true to restart.
func (l *linker) resolve(imp *ast.ImportDecl, from *Module) (*Module, bool, error) {
	var fromPkg *Package
	if from != nil {
		fromPkg = from.Package
	}
	if imp.Path != "" {
		dir := l.dirOf(imp.Pos())
		pkg, err := l.resolver.ResolvePath(imp, dir, fromPkg)
		if err != nil {
			return nil, false, l.errorAt(imp, err)
		}
		if m, ok := l.byName[pkg.Name]; ok {
			if m.Package.ID != pkg.ID {
				return nil, false, l.errorAt(imp, fmt.Errorf("package %q is imported from both %s and %s", pkg.Name, m.Package.ID, pkg.ID))
			}
			return m, false, nil
		}
		m := &Module{Package: pkg}
		l.byName[pkg.Name] = m
		l.byPath[m] = true
		return m, false, nil
	}
	name := imp.Name
	m, ok := l.byName[name]
	if ok && l.byPath[m] {
		return nil, false, l.errorAt(imp, fmt.Errorf("package %q is imported both by name and from %s", name, m.Package.ID))
	}
	if ok && slices.Contains(l.constraints[name], imp.Version) {
		// The package was resolved with these constraints.
		return m, false, nil
	}
	l.constraints[name] = append(l.constraints[name], imp.Version)
	constraints := slices.Clone(l.known[name])
	for _, c := range l.constraints[name] {
		constraints = appendUnique(constraints, c)
	}
	pkg, err := l.resolver.Resolve(name, constraints)
	if err != nil {
		return nil, false, l.errorAt(imp, err)
	}
	if ok {
		if m.Package.ID != pkg.ID {
			// A constraint seen after the package was loaded excludes
			// the version loaded, so start over with the narrower
			// version.
			return nil, true, nil
		}
		return m, false, nil
	}
	if pkg.Name != name {
		return nil, false, l.errorAt(imp, fmt.Errorf("resolver returned package %q for %q", pkg.Name, name))
	}
	m = &Module{Package: pkg}
	l.byName[name] = m
	return m, false, nil
}

func appendUnique(s []string, v string) []string {
	if slices.Contains(s, v) {
		return s
	}
	return append(s, v)
}

func (l *linker) dirOf(pos int) string {
	name := l.files.FileOf(pos).Name
	if i := strings.LastIndexAny(name, `/\`); i >= 0 {
		return name[:i]
	}
	return ""
}

func (l *linker) errorAt(imp *ast.ImportDecl, err error) error {
	l.files.AddError(err.Error(), imp.Pos(), imp.End())
	return l.files.Error()
}

// load parses the scripts of m's package, appending their text to l.files.
func (l *linker) load(m *Module) error {
	for _, f := range m.Package.Files {
		base := l.files.Append(f.Name, f.Text)
		decls, err := parseModule(f.Text, base, l.files)
		if err != nil {
			return err
		}
		m.Decls = append(m.Decls, decls...)
	}
	l.modules = append(l.modules, m)
	return nil
}

func (l *linker) checkCycles() error {
	const (
		visiting = 1
		done     = 2
	)
	state := make(map[*Module]int)
	var stack []*Module
	var visit func(m *Module) error
	visit = func(m *Module) error {
		switch state[m] {
		case visiting:
			k := slices.Index(stack, m)
			var names []string
			for _, s := range append(stack[k:], m) {
				names = append(names, s.Package.Name)
			}
			return fmt.Errorf("import cycle: %s", strings.Join(names, " -> "))
		case done:
			return nil
		}
		state[m] = visiting
		stack = append(stack, m)
		for _, dep := range l.deps[m] {
			if err := visit(dep); err != nil {
				return err
			}
		}
		stack = stack[:len(stack)-1]
		state[m] = done
		return nil
	}
	for _, m := range l.modules {
		if err := visit(m); err != nil {
			return err
		}
	}
	return nil
}

// parseModule parses text, the script of a package at offset base in files,
// which may contain only declarations.
func parseModule(text string, base int, files *srcfiles.List) ([]ast.Decl, error) {
	p, err := Parse("", []byte(text), Entrypoint("Module"), Recover(false))
	if err != nil {
		msg := "parse error"
		// A query must have a statement, so a script that parses as a
		// query but not as a module has one.
		if _, qerr := Parse("", []byte(text), Recover(false)); qerr == nil {
			msg = "package scripts may contain only declarations"
		}
		if err := convertParseErrs(err, msg, base, files); err != nil {
			return nil, err
		}
		return nil, files.Error()
	}
	decls := sliceOf[ast.Decl](p)
	shiftLocs(reflect.ValueOf(decls), base)
	return decls, nil
}

var locType = reflect.TypeFor[ast.Loc]()

// shiftLocs adds offset to each ast.Loc in v.
func shiftLocs(v reflect.Value, offset int) {
	switch v.Kind() {
	case reflect.Pointer, reflect.Interface:
		if !v.IsNil() {
			shiftLocs(v.Elem(), offset)
		}
	case reflect.Slice, reflect.Array:
		for i := range v.Len() {
			shiftLocs(v.Index(i), offset)
		}
	case reflect.Struct:
		if v.Type() == locType && v.CanAddr() {
			loc := v.Addr().Interface().(*ast.Loc)
			if loc.First >= 0 {
				loc.First += offset
			}
			if loc.Last >= 0 {
				loc.Last += offset
			}
			return
		}
		for i := range v.NumField() {
			shiftLocs(v.Field(i), offset)
		}
	}
}

var importType = reflect.TypeFor[*ast.ImportDecl]()

// findImports returns the import declarations in v in the order they appear.
func findImports(v any) []*ast.ImportDecl {
	var out []*ast.ImportDecl
	var walk func(reflect.Value)
	walk = func(v reflect.Value) {
		switch v.Kind() {
		case reflect.Pointer:
			if v.IsNil() {
				return
			}
			if v.Type() == importType {
				out = append(out, v.Interface().(*ast.ImportDecl))
				return
			}
			walk(v.Elem())
		case reflect.Interface:
			if !v.IsNil() {
				walk(v.Elem())
			}
		case reflect.Slice, reflect.Array:
			for i := range v.Len() {
				walk(v.Index(i))
			}
		case reflect.Struct:
			for i := range v.NumField() {
				walk(v.Field(i))
			}
		}
	}
	walk(reflect.ValueOf(v))
	return out
}

// Module returns the module linked for imp or nil if there's none.
func (a *AST) Module(imp *ast.ImportDecl) *Module {
	return a.imports[imp.Pos()]
}

// Modules returns the modules linked into a in the order their packages'
// scripts were appended to a's files.
func (a *AST) Modules() []*Module {
	return a.modules
}

// Bundle is a Resolver for packages that were located elsewhere, e.g., by
// a client that sends them with a query.
type Bundle struct {
	// Packages are the packages by name.
	Packages map[string]*Package
	// Paths are the packages imported by path keyed by the position of
	// their import declarations.
	Paths map[int]*Package
}

func (b *Bundle) Resolve(name string, _ []string) (*Package, error) {
	if pkg, ok := b.Packages[name]; ok {
		return pkg, nil
	}
	return nil, fmt.Errorf("package %q not found", name)
}

func (b *Bundle) ResolvePath(imp *ast.ImportDecl, _ string, _ *Package) (*Package, error) {
	if pkg, ok := b.Paths[imp.Pos()]; ok {
		return pkg, nil
	}
	return nil, fmt.Errorf("package %q not found", imp.Path)
}
