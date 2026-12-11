package rm

import (
	"errors"
	"flag"
	"fmt"

	"github.com/superdb/super/cmd/super/pkg"
	"github.com/superdb/super/pkg/charm"
)

var spec = &charm.Spec{
	Name:  "rm",
	Usage: "rm [ -q ] name[@version] ...",
	Short: "remove installed packages",
	Long: `
The rm command removes the installed versions of each package that match name
or name@version (e.g., geo for all versions, geo@1 for all 1.x.x versions, or
geo@1.2.3 for one).  The directory of a linked package isn't removed.

See https://superdb.org/command/pkg.html#super-pkg-rm
`,
	New: New,
}

func init() {
	pkg.Spec.Add(spec)
}

type Command struct {
	*pkg.Command
	quiet bool
}

func New(parent charm.Command, f *flag.FlagSet) (charm.Command, error) {
	c := &Command{Command: parent.(*pkg.Command)}
	f.BoolVar(&c.quiet, "q", false, "quiet mode")
	return c, nil
}

func (c *Command) Run(args []string) error {
	_, cleanup, err := c.Init()
	if err != nil {
		return err
	}
	defer cleanup()
	if len(args) == 0 {
		return errors.New("rm requires at least one package name")
	}
	in, err := c.Installer()
	if err != nil {
		return err
	}
	for _, arg := range args {
		entries, err := in.Remove(arg)
		if err != nil {
			return err
		}
		if !c.quiet {
			for _, e := range entries {
				fmt.Printf("%s removed\n", e.String())
			}
		}
	}
	return nil
}
