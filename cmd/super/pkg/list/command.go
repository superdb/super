package list

import (
	"errors"
	"flag"
	"fmt"
	"os"
	"text/tabwriter"

	"github.com/superdb/super/cmd/super/pkg"
	"github.com/superdb/super/pkg/charm"
	"github.com/superdb/super/pkg/packages"
)

var spec = &charm.Spec{
	Name:  "list",
	Usage: "list [name[@version]]",
	Short: "list installed packages",
	Long: `
The list command lists the installed versions of packages, optionally only
those matching name or name@version (e.g., geo@1).

See https://superdb.org/command/pkg.html#super-pkg-list
`,
	New: New,
}

func init() {
	pkg.Spec.Add(spec)
}

type Command struct {
	*pkg.Command
}

func New(parent charm.Command, f *flag.FlagSet) (charm.Command, error) {
	return &Command{Command: parent.(*pkg.Command)}, nil
}

func (c *Command) Run(args []string) error {
	_, cleanup, err := c.Init()
	if err != nil {
		return err
	}
	defer cleanup()
	if len(args) > 1 {
		return errors.New("too many arguments")
	}
	in, err := c.Installer()
	if err != nil {
		return err
	}
	ix, err := in.Cache.LoadIndex()
	if err != nil {
		return err
	}
	entries := ix.Entries
	if len(args) == 1 {
		name, constraint, err := packages.ParseSpec(args[0])
		if err != nil {
			return err
		}
		entries = ix.Select(name, constraint)
	}
	w := tabwriter.NewWriter(os.Stdout, 0, 8, 2, ' ', 0)
	for _, e := range entries {
		var note string
		switch {
		case e.Linked:
			note = " (linked)"
		case e.SHA != "":
			note = fmt.Sprintf(" (%.12s)", e.SHA)
		}
		fmt.Fprintf(w, "%s\t%s\t%s%s\n", e.Name, e.Version, e.Source, note)
	}
	return w.Flush()
}
