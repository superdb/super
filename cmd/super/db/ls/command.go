package ls

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"strings"
	"uuid"

	"github.com/superdb/super"
	"github.com/superdb/super/cli/outputflags"
	"github.com/superdb/super/cmd/super/db"
	"github.com/superdb/super/compiler/srcfiles"
	dbapi "github.com/superdb/super/db/api"
	"github.com/superdb/super/pkg/charm"
	"github.com/superdb/super/pkg/storage"
	"github.com/superdb/super/runtime"
	"github.com/superdb/super/vector/vio"
)

var spec = &charm.Spec{
	Name:  "ls",
	Usage: "ls [options] [table|folder]",
	Short: "list tables in a database or folder or branches in a table",
	Long: `
See https://superdb.org/command/db.html#super-db-ls
`,
	New: New,
}

func init() {
	db.Spec.Add(spec)
}

type Command struct {
	*db.Command
	at          string
	outputFlags outputflags.Flags
}

func New(parent charm.Command, f *flag.FlagSet) (charm.Command, error) {
	c := &Command{Command: parent.(*db.Command)}
	c.outputFlags.Format = "db"
	c.outputFlags.SetFlags(f)
	return c, nil
}

func (c *Command) Run(args []string) error {
	var name string
	switch len(args) {
	case 0:
	case 1:
		name = args[0]
	default:
		return errors.New("too many arguments")
	}
	ctx, cleanup, err := c.Init(&c.outputFlags)
	if err != nil {
		return err
	}
	defer cleanup()
	local := storage.NewLocalEngine()
	db, err := c.DBFlags.Open(ctx)
	if err != nil {
		return err
	}
	query := "from :tables"
	var queryArgs []string
	if name != "" {
		query, queryArgs, err = tableOrFolderQuery(ctx, db, name)
		if err != nil {
			return err
		}
	}
	//XXX at should be a date/time
	var at uuid.UUID
	if c.at != "" {
		at, err = uuid.Parse(c.at)
		if err != nil {
			return err
		}
		query = fmt.Sprintf("%s at %s", query, at)
	}
	sctx := super.NewContext()
	w, err := c.outputFlags.Open(ctx, sctx, local)
	if err != nil {
		return err
	}
	q, err := db.QueryWithArgs(ctx, sctx, srcfiles.Plain(query), queryArgs)
	if err != nil {
		w.Close()
		return err
	}
	defer q.Close()
	defer q.Pull(true)
	err = vio.Copy(w, q)
	if closeErr := w.Close(); err == nil {
		err = closeErr
	}
	return err
}

// tableOrFolderQuery returns a query and its args that list the branches of
// the table name or the tables in the folder name.
func tableOrFolderQuery(ctx context.Context, db runtime.Database, name string) (string, []string, error) {
	id, folder, err := dbapi.LookupTableOrFolder(ctx, db, name)
	if err != nil {
		return "", nil, err
	}
	if len(folder) == 0 {
		return fmt.Sprintf("from '%s':branches", id), nil, nil
	}
	prefix := strings.TrimSuffix(name, "/") + "/"
	return "from :tables | where position(name, args[0]) == 1 and name != args[0] | sort name", []string{prefix}, nil
}
