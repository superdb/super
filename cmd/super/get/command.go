package get

import (
	"errors"
	"flag"
	"fmt"
	"strings"

	"github.com/superdb/super/cmd/super/root"
	"github.com/superdb/super/compiler/parser"
	"github.com/superdb/super/pkg/charm"
	"github.com/superdb/super/pkg/packages"
)

var spec = &charm.Spec{
	Name:  "get",
	Usage: "get [ -u ] [ -link ] [ -as name ] source | get -u name[@version]",
	Short: "install a SuperSQL package",
	Long: `
The get command installs the package at source in the package cache in
$SUPER_HOME/packages (default ~/.super/packages).  The source may be a local
directory (a path beginning with /, ./, ../, or ~), a GitHub repository
(github.com/owner/repo[/subdir][@ref]), or a GitHub Gist
(gist.github.com/[user/]id[@revision]).  With -u and a package name instead of
a source, get reinstalls the package from the source it was installed from.

See https://superdb.org/command/get.html
`,
	New: New,
}

func init() {
	root.Super.Add(spec)
}

type Command struct {
	*root.Command
	update bool
	link   bool
	as     string
	quiet  bool
}

func New(parent charm.Command, f *flag.FlagSet) (charm.Command, error) {
	c := &Command{Command: parent.(*root.Command)}
	f.BoolVar(&c.update, "u", false, "replace an installed version or reinstall a package by name")
	f.BoolVar(&c.link, "link", false, "install a local package in place instead of copying it")
	f.StringVar(&c.as, "as", "", "install under `name` instead of the name in the package's manifest")
	f.BoolVar(&c.quiet, "q", false, "quiet mode")
	return c, nil
}

func (c *Command) Run(args []string) error {
	ctx, cleanup, err := c.Init()
	if err != nil {
		return err
	}
	defer cleanup()
	if len(args) != 1 {
		return errors.New("get requires one argument: a package source")
	}
	cache, err := packages.OpenCache()
	if err != nil {
		return err
	}
	in := &packages.Installer{
		Cache: cache,
		Check: func(pkg *parser.Package) error {
			return Check(ctx, cache, pkg)
		},
	}
	var e *packages.Entry
	if isSpec(args[0]) {
		if !c.update {
			return fmt.Errorf("%q is not a package source (a local path must begin with /, ./, ../, or ~, and -u reinstalls an installed package)", args[0])
		}
		if c.link || c.as != "" {
			return errors.New("-link and -as cannot be used to reinstall a package by name")
		}
		e, err = in.Update(ctx, args[0])
	} else {
		e, err = in.Get(ctx, args[0], packages.GetOptions{Update: c.update, Link: c.link, As: c.as})
	}
	if err != nil {
		return err
	}
	if !c.quiet {
		if e.Linked {
			fmt.Printf("%s linked to %s\n", e, e.Path)
		} else {
			fmt.Printf("%s installed from %s\n", e, e.Source)
		}
	}
	return nil
}

// isSpec reports whether arg references an installed package (e.g., geo or
// geo@1) rather than a source.
func isSpec(arg string) bool {
	if packages.IsLocalSource(arg) {
		return false
	}
	name, _, _ := strings.Cut(arg, "@")
	return packages.ValidName(name)
}
