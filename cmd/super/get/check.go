package get

import (
	"context"
	"fmt"

	"github.com/superdb/super/compiler"
	"github.com/superdb/super/compiler/parser"
	"github.com/superdb/super/pkg/packages"
	"github.com/superdb/super/pkg/storage"
	"github.com/superdb/super/runtime/exec"
)

// Check compiles pkg, a package to be installed in cache, by compiling a
// query that imports it, and returns any errors.  The packages that pkg
// imports must be installed in cache.
func Check(ctx context.Context, cache *packages.Cache, pkg *parser.Package) error {
	p, err := parser.ParseText(fmt.Sprintf("import %s\nvalues 1", pkg.Name))
	if err != nil {
		return err
	}
	r := &checkResolver{pkg: pkg, Resolver: &packages.Resolver{Cache: cache}}
	if err := parser.Link(p, r); err != nil {
		return err
	}
	env := exec.NewEnvironment(storage.NewLocalEngine(), nil)
	_, err = compiler.Analyze(ctx, p, env, false)
	return err
}

// checkResolver resolves the package being checked and otherwise resolves
// installed packages.
type checkResolver struct {
	pkg *parser.Package
	*packages.Resolver
}

func (c *checkResolver) Resolve(name string, constraints []string) (*parser.Package, error) {
	if name == c.pkg.Name {
		return c.pkg, nil
	}
	return c.Resolver.Resolve(name, constraints)
}
