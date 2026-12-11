package drop

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"strings"
	"uuid"

	"github.com/superdb/super/cmd/super/db"
	dbapi "github.com/superdb/super/db/api"
	"github.com/superdb/super/pkg/charm"
	"github.com/superdb/super/runtime"
)

var spec = &charm.Spec{
	Name:  "drop",
	Usage: "drop [-r] table|folder/",
	Short: "delete a table or a folder of tables from a database",
	Long: `
See https://superdb.org/command/db.html#super-db-drop
`,
	New: New,
}

func init() {
	db.Spec.Add(spec)
}

type Command struct {
	*db.Command
	force     bool
	recursive bool
}

func New(parent charm.Command, f *flag.FlagSet) (charm.Command, error) {
	c := &Command{Command: parent.(*db.Command)}
	f.BoolVar(&c.force, "f", false, "do not prompt for confirmation")
	f.BoolVar(&c.recursive, "r", false, "delete all tables in a folder")
	return c, nil
}

func (c *Command) Run(args []string) error {
	ctx, cleanup, err := c.Init()
	if err != nil {
		return err
	}
	defer cleanup()
	if len(args) != 1 || args[0] == "" {
		return errors.New("a single table or folder name must be specified")
	}
	db, err := c.DBFlags.Open(ctx)
	if err != nil {
		return err
	}
	name := args[0]
	if c.recursive && !strings.HasSuffix(name, "/") {
		name += "/"
	}
	t, err := dbapi.LookupTableOrFolder(ctx, db, name)
	if err != nil {
		return err
	}
	if t.Folder == "" {
		if c.recursive {
			return fmt.Errorf("%s: folder not found", name)
		}
		return c.dropTable(ctx, db, name, t.TableID)
	}
	if !c.recursive && !strings.HasSuffix(name, "/") {
		return fmt.Errorf("%s: not a table but a folder of %s (use \"super db drop -r %s\" to delete the folder)", name, plural(len(t.Tables)), name)
	}
	return c.dropFolder(ctx, db, t)
}

func (c *Command) dropTable(ctx context.Context, db runtime.Database, name string, id uuid.UUID) error {
	if err := c.confirm(fmt.Sprintf("table %q", name)); err != nil {
		return err
	}
	if err := db.RemoveTable(ctx, id); err != nil {
		return err
	}
	if !c.DBFlags.Quiet {
		fmt.Printf("table deleted: %s\n", name)
	}
	return nil
}

// dropFolder deletes the tables in a folder one at a time since the table
// journal cannot delete several tables atomically.  If an error occurs, tables
// already deleted stay deleted.  After confirmation, it deletes only the
// confirmed tables still in the folder in case some were renamed meanwhile.
func (c *Command) dropFolder(ctx context.Context, db runtime.Database, t *dbapi.TableOrFolder) error {
	if err := c.confirm(fmt.Sprintf("%s in folder %q", plural(len(t.Tables)), t.Folder)); err != nil {
		return err
	}
	confirmed := make(map[uuid.UUID]bool, len(t.Tables))
	for _, config := range t.Tables {
		confirmed[config.ID] = true
	}
	current, err := dbapi.GetFolder(ctx, db, t.Folder)
	if err != nil {
		return err
	}
	for _, config := range current {
		if !confirmed[config.ID] {
			continue
		}
		if err := db.RemoveTable(ctx, config.ID); err != nil {
			return fmt.Errorf("%s: %w", config.Name, err)
		}
		if !c.DBFlags.Quiet {
			fmt.Printf("table deleted: %s\n", config.Name)
		}
	}
	return nil
}

func plural(n int) string {
	if n == 1 {
		return "1 table"
	}
	return fmt.Sprintf("%d tables", n)
}

func (c *Command) confirm(what string) error {
	if c.force {
		return nil
	}
	fmt.Printf("Are you sure you want to delete %s? There is no going back... [y|n]\n", what)
	var input string
	if _, err := fmt.Scanln(&input); err != nil {
		return err
	}
	input = strings.ToLower(input)
	if input == "y" || input == "yes" {
		return nil
	}
	return errors.New("operation canceled")
}
