package pkg

import (
	"flag"

	"github.com/superdb/super/cmd/super/root"
	"github.com/superdb/super/pkg/charm"
	"github.com/superdb/super/pkg/packages"
)

var Spec = &charm.Spec{
	Name:  "pkg",
	Usage: "pkg <sub-command> [options] [arguments...]",
	Short: "manage installed SuperSQL packages",
	Long: `
See https://superdb.org/command/pkg.html
`,
	New: New,
}

func init() {
	root.Super.Add(Spec)
}

type Command struct {
	*root.Command
}

func New(parent charm.Command, f *flag.FlagSet) (charm.Command, error) {
	return &Command{Command: parent.(*root.Command)}, nil
}

func (c *Command) Run(args []string) error {
	return charm.NoRun(args)
}

func (c *Command) Installer() (*packages.Installer, error) {
	cache, err := packages.OpenCache()
	if err != nil {
		return nil, err
	}
	return &packages.Installer{Cache: cache}, nil
}
