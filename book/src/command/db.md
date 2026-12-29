# super db

`super db` is a sub-command of [super](super.md) to manage and query SuperDB
[databases](../database/intro.md).

The `super db` command is invoked either by itself to run a query:
```
super db -c <query> | -I <query-file> [ options ] [ - ]
```
or with a [sub-command](#sub-commands):
```
super db <sub-command> [options]...
```

By default, commands that display database metadata
(e.g., [log](#super-db-log) or [ls](#super-db-ls))
use a text format.  However, the `-f` option can be used
to specify any supported [output format](formats.md).

## Concepts

A SuperDB database resides in a directory in a storage system located by its path,
called the _storage path_, which may be either:
* a local file system defined by the path to the directory containing the database, or
* cloud storage as defined by a URL indicating the root location of the database.

>[!NOTE]
> Currently, only [S3](../dev/integrations/s3.md) is supported for cloud storage.
> Support is very early and little work has been done on optimizing S3 performance.

The contents of the database are entirely defined by the data located
at its storage path and requires no auxiliary databases or other third-party services
to interpret the database.

### Storage Layer

Data is arranged in a database as a set of _tables_, which are comprised of one
or more _branches_, which consist of a sequence of _commits_.

The database storage model is intended to perform well with cloud object stores.
All of the meta-data describing the tables, branches, commit history,
and so forth is stored as objects inside of the database.  There is no need
to set up and manage an auxiliary metadata store or catalog.

Commits are immutable and named with globally unique IDs,
and many commands may reference various database entities by their ID, e.g.,
* _Table ID_ - the ID of a table
* _Commit object ID_ - the ID of a commit object
* _Data object ID_ - the ID of a committed data object

Data is added and deleted from a database only with new commits that
are transactionally consistent at the level of a commit.  Thus, each
commit point provides a completely
consistent view of an arbitrary amount of committed data
at a specific point in time.

### Folders

Tables may be organized into _folders_ by giving them hierarchical,
`/`-separated names, e.g., `netflow/events` is the table `events` in the
folder `netflow`, and `demos/sales/q1` is the table `q1` in the folder
`sales`, which is in the folder `demos`.

A folder is not created or deleted on its own.  It exists only while a table
is in it: creating `netflow/events` creates the folder `netflow`, and dropping
the last table in `netflow` removes it.

A table name, whether given on [create](#super-db-create) or
[rename](#super-db-rename), must follow these rules:
* it is not empty and is not `HEAD`,
* it does not begin or end with `/`,
* it does not contain an empty segment (i.e., `//`), and
* it does not contain a `.` or `..` segment.

A table and a folder may not share a name, so, for example, the tables
`netflow` and `netflow/events` cannot both exist.  A table may be renamed into a
folder named after itself, e.g., `netflow` may be renamed to `netflow/events`.

[ls](#super-db-ls) lists the tables in a folder, [drop](#super-db-drop) `-r`
drops them, and the [from](../super-sql/operators/from.md) operator queries
them, e.g., `from netflow/events` or, with a glob, `from netflow/*` for every
table in `netflow` and in the folders beneath it.

### Database Connection

`super db` may run queries directly on the storage layer or via a service endpoint.

A service endpoint is instantiated with the [serve](#super-db-serve) subcommand.

You _connect_ to a database with the [super db attach](#super-db-attach)
command, or for a single command with the `-attach` option, by giving
the location of a database, which may be:
* the storage path of a database (i.e., S3 URL or file system path), or
* an HTTPS URL that points to a SuperDB service endpoint.

In the case of a service endpoint, `attach` also performs any
authentication the service requires.

The [init](#super-db-init) and [serve](#super-db-serve) commands do not
use the attached database. They always take the path to the root of the
database as an argument.

### Committish

Many `super db` commands operate with respect to a commit.
While commit objects are always referenceable by their commit ID, it is also convenient
to refer to the commit object at the tip of a branch.

The entity that represents either a commit ID or a branch is called a _committish_.
A committish is always relative to the table and has the form:
* `<table>@<id>` or
* `<table>@<branch>`

where `<table>` is a table name or table ID, `<id>` is a commit ID,
and `<branch>` is a branch name.

In particular, the working branch set by the [use](#super-db-use) sub-command
is a committish.

A committish may be abbreviated in several ways where the missing detail is
obtained from the working-branch committish, e.g.,
* `<table>` - When just a table name is given, then the committish is assumed to be
`<table>@main`.
* `@<id>` or `<id>`- When an ID is given (optionally with the `@` prefix), then the committish is assumed to be `<table>@<id>` where `table` is obtained from the working-branch committish.
* `@<branch>` - When a branch name is given with the `@` prefix, then the committish is assumed to be `<table>@<id>` where `<table>` is obtained from the working-branch committish.

### Sort Key

Data in a table may be organized with a sort key to improve performance for certain use
cases.  The sort key may be ascending or descending.

The sort key is specified with the [create](#super-db-create) sub-command.

For example, a time series database with time represented by a timestamp
`ts` could use `ts` as the sort key.

A table may have multiple sort keys that order its values, each ascending or
descending, e.g., `host,ts:desc`.  Values are ordered by the primary key
first, then by the secondary key if their primary keys are equal, and so on.
The order of values whose sort keys are all equal is undefined.

## Running a Query

When `super db` is invoked without a `db` sub-command and
a query is specified, `super db` executes the
SuperDB query engine attached to the database storage layer.

In addition to inputs from database tables, URLs may be referenced
within the query text as described in [input data section](input.md).

For built-in command help and a listing of all available options,
simply run `super db` without any arguments.

When running a query attached to a database, the options include:

* [Global](options.md#global)
* [Database](options.md#database)
* [Query](options.md#query)
* [Input](options.md#input)
* [Output](options.md#output)

A database query typically begins with a [from](../super-sql/operators/from.md) operator
indicating the table and branch to use as input.
If a table is provided to `from` without a branch name, then branch
"main" is assumed.

Output is sent to a [file or stdout](output.md).

The query text may also be a [script](../super-sql/statements/intro.md)
of statements separated by semicolons, including commands like
[CREATE TABLE](../super-sql/statements/create-table.md) and
[INSERT](../super-sql/statements/insert.md) that modify the database.

If the single argument `-` follows the query, then the lines of standard input
are assembled into a string array called `args` as a
[constant](../super-sql/declarations/constants.md)
appearing in the main scope of the query, e.g.,
```
printf 'a\nb\n' | super db -s -c 'values args' -
```
produces `["a","b"]`.

This example reads every record from the full key range of the `logs` table
and sends the results to stdout.

```
super db -c 'from logs'
```

We can narrow the span of the query by specifying a filter on the database
[sort key](#sort-key):
```
super db -c 'from logs | ts >= 2018-03-24T17:36:30.090766Z and ts <= 2018-03-24T17:36:30.090758Z'
```

When querying data to the [BSUP](../formats/bsup.md) output format,
output from a table can be easily piped to other commands like `super`, e.g.,
```
super db -f bsup -c 'from logs' | super -s -c 'count() by field' -
```
Of course, it's even more efficient to run the second query from within the
first query like this:
```
super db -s -c 'from logs | count() by field'
```
By default, the `query` command scans table data in sort-key order though
the query optimizer may, in general, reorder the scan to optimize searches,
aggregations, and joins.

#### Meta-queries

Commit history, metadata about data objects, database and table configuration,
etc. can all be queried and
returned as super-structured data, which in turn, can be queried.

These structures are introspected using meta-queries that simply
specify a metadata source using an extended syntax in the `from` operator.
There are three types of meta-queries:
* `from :<meta>` - database level
* `from table:<meta>` - table level
* `from table[@<branch>]<:meta>` - branch level

`<meta>` is the name of the metadata being queried. The available metadata
sources vary based on level.

For example, a list of tables with configuration data can be obtained
in the SUP format as follows:
```
super db -S -c "from :tables"
```
This meta-query produces a list of branches in a table called `logs`:
```
super db -S -c "from logs:branches"
```
You can filter the results just like any query,
e.g., to look for particular branch:
```
super db -S -c "from logs:branches | branch.name=='main'"
```

This meta-query produces a list of the data objects in the `live` branch
of table `logs`:
```
super db -S -c "from logs@live:objects"
```

You can also pretty-print in human-readable form most of the metadata records
using the "db" format, e.g.,
```
super db -f db -c "from logs@live:objects"
```

The `main` branch is queried by default if an explicit branch is not specified,
e.g.,

```
super db -f db -c "from logs:objects"
```

## Sub-commands

* [attach](#super-db-attach) attach local CLI to a database
* [branch](#super-db-branch) create a new branch in a table
* [compact](#super-db-compact) compact data objects on a table branch
* [create](#super-db-create) create a new table in a database
* [delete](#super-db-delete) delete data from a table
* [detach](#super-db-detach) detach local CLI from database
* [drop](#super-db-drop) remove a table from a database
* [init](#super-db-init) create and initialize a new database
* [load](#super-db-load) load data into database
* [log](#super-db-log) display the commit log
* [ls](#super-db-ls) list the tables in a database
* [manage](#super-db-manage) run regular maintenance on a database
* [mcp](#super-db-mcp) run a Model Context Protocol (MCP) server for AI agents
* [merge](#super-db-merge) merged data from one branch to another
* [rename](#super-db-rename) rename a table
* [revert](#super-db-revert) reverse an old commit
* [serve](#super-db-serve)  run a SuperDB service endpoint
* [use](#super-db-use) set working branch for `db` commands
* [vacate](#super-db-vacate) truncate a table's commit history by removing old commits
* [vacuum](#super-db-vacuum) vacuum deleted storage in database

### super db attach

```
super db attach [options] [endpoint]
```
* [Global](options.md#global)
* [Database](options.md#database)

The `attach` command binds the local CLI to a database, or, if the `endpoint`
argument is not provided, shows the currently attached database.

The `endpoint` argument specifies a local file system path,
an `s3` URL, or the URL of a service endpoint.
When connecting to a service that requires authentication,
attach initiates a login to obtain credentials.

The `-login` flag forces a login even when existing credentials are in place.
The `-token` flag may be used to specify the authentication secret directly
without invoking a login process.

### super db branch
```
super db branch [options] [name]
```
* `-use <committish>` commit to use, i.e., table, table@branch, or table@commit
* [Global](options.md#global)
* [Database](options.md#database)
* [Output](options.md#output)

The `branch` command creates a branch with the name `name` that points
to the tip of the working branch or, if the `name` argument is not provided,
lists the existing branches of the selected table.

For example, this branch command
```
super db branch -use logs@main staging
```
creates a new branch called "staging" in table "logs", which points to
the same commit object as the "main" branch.  Once created, commits
to the "staging" branch will be added to the commit history without
affecting the "main" branch and each branch can be queried independently
at any time.

Supposing the `main` branch of `logs` was already the working branch,
then you could create the new branch called "staging" by simply saying
```
super db branch staging
```
Likewise, you can delete a branch with `-d`:
```
super db branch -d staging
```
No data is
deleted by this operation and the deleted branch can be easily recreated by
running the branch command again with the commit ID desired.

You can list the branches as follows:
```
super db branch
```

If no branch is currently checked out, then "-use table@base" can be
supplied to specify the desired table for the new branch.

### super db compact

```
super db compact id id [ id... ]
```
* [Global](options.md#global)
* [Database](options.md#database)
* [Output](options.md#output)
* [Commit](options.md#commit)

The `compact` command takes a list of one or more
data object IDs, writes the values
in those objects to a sequence of new, non-overlapping objects, and
creates a commit on HEAD replacing the old objects with the new ones.

### super db create

```
super db create [-orderby key[:asc|:desc][,key[:asc|:desc]...]] [-type type] <name>
```
* `-framecap n` target number of values in each BSUP frame of a data object (default 20000)
* `-objectcap n` target number of values in each data object (default 1048576)
* `-orderby keys` comma-separated sort keys, primary first, each with optional :asc or :desc suffix, to organize data in the table (cannot be changed)
* `-type type` [SUP](../formats/sup.md) type to which all values loaded into the table are cast (cannot be changed)
* `-use` select created table as the current working table (default "false")
* [Global](options.md#global)
* [Database](options.md#database)
* [Output](options.md#output)

The `create` command creates a new data table with the given name,
which may be any valid UTF-8 string that follows the
[name rules](#folders).  A name with `/` creates the table in a
[folder](#folders), e.g., `super db create netflow/events`.

The `-orderby` option indicates the [sort key](#sort-key) that is used to sort
the data in the table, which may be in ascending or descending order.
Multiple sort keys may be given, primary key first, separated by commas, e.g.,
`-orderby host,ts:desc` sorts by `host` ascending and then by `ts` descending.
A key without a suffix is ascending.

If a sort key is not specified, the table is unsorted.

The `-type` option gives the table a type, e.g., `-type '{a:int64,b:string}'`,
to which every value loaded into the table is cast, as with
[CREATE SUPER TABLE](../super-sql/statements/create-super-table.md).
A value that can't be cast fails the load.  Without `-type`, a table
holds values of any type.

Tables may also be created with the
[CREATE TABLE](../super-sql/statements/create-table.md) and
[CREATE SUPER TABLE](../super-sql/statements/create-super-table.md)
statements.

The `-objectcap` option sets the target number of values in each of the
table's data objects, which [manage](#super-db-manage) uses when compacting
the table.

A newly created table is initialized with a branch called `main`.

> [!NOTE]
> Tables can be used without thinking about branches.  When referencing a table without
> a branch, the tooling presumes the "main" branch as the default, and everything
> can be done on main without having to think about branching.

### super db delete

```
super db delete [options] <id> [<id>...]
super db delete [options] -where <filter>
```
* `-use committish` commit to use, i.e., table, table@branch, or table@commit
* `-where predicate` delete by any SuperSQL predicate
* [Global](options.md#global)
* [Database](options.md#database)
* [Output](options.md#output)
* [Commit](options.md#commit)

The `delete` command removes one or more data objects indicated by their ID from a table.
This command
simply removes the data from the branch without actually deleting the
underlying data objects thereby allowing time travel to work in the face
of deletes.  Permanent deletion of underlying data objects is handled by the
separate [vacuum](#super-db-vacuum) command.

If the `-where` flag is specified, delete will remove all values for which the
provided filter expression is true.  The value provided to `-where` must be a
single filter expression, e.g.:

```
super db delete -where 'ts > 2022-10-05T17:20:00Z and ts < 2022-10-05T17:21:00Z'
```

### super db detach

```
super db detach
```
* [Global](options.md#global)
* [Database](options.md#database)

The `detach` command disconnects the CLI from a database and
clears authentication credentials when present from local storage.
It also clears HEAD.

### super db drop

```
super db drop [options] <name>|<id>
super db drop [options] -r <folder>
super db drop [options] <folder>/
```
* `-f` do not prompt for confirmation
* `-r` delete all tables in a folder
* [Global](options.md#global)
* [Database](options.md#database)
* [Output](options.md#output)

The `drop` command deletes a table and all of its constituent data,
as does the [DROP TABLE](../super-sql/statements/drop-table.md) statement.

With `-r` or a name ending in `/`, `drop` deletes every table in the
[folder](#folders) and in the folders beneath it, printing
`table deleted: <name>` for each one unless `-q` is given.
Tables are deleted one at a time, so if an error stops `drop` partway, the
tables already deleted stay deleted.  A table that is added to the folder or
moved out of it after `drop` starts is not deleted, except that a service
running a version of SuperDB from before folders may delete a table that is
moved out after you confirm.  Dropping a folder without `-r` or a trailing `/`
is an error.

**DANGER ZONE.**  You must confirm that you want to delete
the table or the folder's tables to proceed.  The `-f` option can be used to
force the deletion without confirmation.

### super db init

```
super db init <path>
```
* [Global](options.md#global)
* [Database](options.md#database)

A new empty database is created and initialized with the `init` command.
The required `path` argument is the storage path of the root of the
new database, i.e., a file system path or an S3 URL.
`init` does not use the attached database.

If the database already exists, `init` reports an error and does nothing.

Otherwise, the `init` command writes the initial cloud objects to the
storage path to create a new, empty database at the specified path.

### super db load

```
super db load [options] input [input ...]
```
* `-use <committish>` commit to use, i.e., table, table@branch, or table@commit
* [Global](options.md#global)
* [Database](options.md#database)
* [Input](options.md#input)
* [Output](options.md#output)

The `load` command commits new data to a branch of a table.

Run `super db load -h` for a list of command-line options.

Note that there is no need to define a schema before loading data
as all super-structured data is _self describing_ and can be queried in a
schema-agnostic fashion.  Data of any _shape_ can be stored in a table
without a type and arbitrary data _shapes_ can coexist side by side.
If the table has a [type](../database/intro.md#tables), each value is
cast to it, and if any value can't be cast, the load fails and nothing
is committed.

As with [super](super.md),
the [input arguments](super.md#options) can be in
any [supported format](formats.md) and
the input format is auto-detected if `-i` is not provided.  Likewise,
the inputs may be URLs, in which case, the `load` command streams
the data from a Web server or [S3](../dev/integrations/s3.md)
and into the database.

When data is loaded, it is broken up into objects of a target size determined
by the table's `threshold` parameter (which defaults to 500MiB but can be configured
when the table is created).  Each object is sorted by the [sort key](#sort-key) but
a sequence of objects is not guaranteed to be globally sorted.  When lots
of small or unsorted commits occur, data can be fragmented.  The performance
impact of fragmentation can be eliminated by regularly [compacting](#super-db-manage)
tables.

For example, this command
```
super db load sample1.json sample2.bsup sample3.sup
```
loads files of varying formats in a single commit to the working branch.

An alternative branch may be specified with a branch reference with the
`-use` option, i.e., `<table>@<branch>`.  Supposing a branch
called `live` existed, data can be committed into this branch as follows:
```
super db load -use logs@live sample.bsup
```
Or, as mentioned above, you can set the default branch for the load command
via the [use](#super-db-use) sub-command:
```
super db use logs@live
super db load sample.bsup
```
During a `load` operation, a commit is broken out into units called _data objects_
where a target object size is configured into the table,
typically 100MB-1GB.  The records within each object are sorted by the sort key.
A data object is presumed by the implementation
to fit into the memory of an intake worker node
so that such a sort can be trivially accomplished.

Data added to a table can arrive in any order with respect to its sort key.
While each object is sorted before it is written,
the collection of objects is generally not sorted.

Each load operation creates a single commit,
which includes:
* an author and message string,
* a timestamp computed by the server, and
* an optional metadata field of any type expressed as a Super (SUP) value.
This data has the type signature:
```
{
    author: string,
    date: timestamp,
    message: string,
    meta: <any>
}
```
where `<any>` is the type of any optionally attached metadata .
For example, this command sets the `author` and `message` fields:
```
super db load -user user@example.com -message "new version of prod dataset" ...
```
If these fields are not specified, then the system will fill them in
with the user obtained from the session and a message that is descriptive
of the action.

The `date` field here is used by the database for time travel
through the branch and table history, allowing you to see the state of
branches at any time in their commit history.

Arbitrary metadata expressed as any [SUP value](../formats/sup.md)
may be attached to a commit via the `-meta` flag.  This allows an application
or user to transactionally commit metadata alongside committed data for any
purpose.  This approach allows external applications to implement arbitrary
data provenance and audit capabilities by embedding custom metadata in the
commit history.

Since commit objects are stored as BSUP, the metadata can easily be
queried by running the `log -f bsup` to retrieve the log in BSUP format,
for example, and using [super](super.md) to pull the metadata out
as in:
```
super db log -f bsup | super -c 'has(meta) | values {id,meta}' -
```

### super db log

```
super db log [options] [committish]
```
* [Global](options.md#global)
* [Database](options.md#database)
* [Output](options.md#output)

The `log` command, like `git log`, displays a history of the commits
starting from any commit, expressed as a [committish](#committish).  If no argument is
given, the tip of the working branch is used.

Run `super db log -h` for a list of command-line options.

To understand the log contents, the `load` operation is actually
decomposed into two steps under the covers:
an "add" step stores one or more
new immutable data objects in the table and a "commit" step
materializes the objects into a branch with an ACID transaction.
This updates the branch pointer to point at a new commit object
referencing the data objects where the new commit object's parent
points at the branch's previous commit object, thus forming a path
through the object tree.

The `log` command prints the commit ID of each commit object in that path
from the current pointer back through history to the first commit object.

A commit object includes
an optional author and message, along with a required timestamp,
that is stored in the commit journal for reference.  These values may
be specified as options to the [load](#super-db-load) sub-command,
and are also available in the SuperDB API for automation.

>[!NOTE]
> The branchlog meta-query source is not yet implemented.

### super db ls

```
super db ls [options] [table|folder]
```
* [Global](options.md#global)
* [Database](options.md#database)
* [Output](options.md#output)

The `ls` command lists tables in a database or a folder or branches in a table.

By default, all tables in the database are listed along with each table's unique ID
and [sort key](#sort-key)

If a table name or table ID is given, then the table's branches are listed along
with the ID of their commit object, which points at the tip of each branch.

If a [folder](#folders) is given, i.e., a name that ends with `/` or that is
not a table but has tables beneath it, then the tables in the folder and in
the folders beneath it are listed, sorted by name, in the same format as all
tables, e.g.,
```
super db ls netflow
```
lists `netflow/events` and `netflow/sub/flows` but not `netflow2/events`.

### super db manage

```
super db manage [options]
```
* `-config path` path of manage YAML config file
* `-interval duration` interval between updates (applicable only with -monitor)
* `-log.devmode` development mode
* `-log.filemode`
* `-log.level level` logging level (default "info")
* `-log.path path` path to send logs (values: stderr, stdout, path in file system) (default "stderr")
* `-monitor` continuously monitor the database for updates
* `-table table` table to manage (all if unset, can be specified multiple times)
* [Global](options.md#global)
* [Database](options.md#database)
* [Output](options.md#output)

The `manage` command performs maintenance tasks on a database.

Currently the only supported task is _compaction_, which reduces fragmentation
by reading data objects in a table and writing their contents back to large,
non-overlapping objects.  The table's `-objectcap` (see
[create](#super-db-create)) sets the target number of values per object.

For a table with a sort key, compaction merges objects whose key ranges
overlap and also merges neighboring objects in key order when their combined
size fits within the target.  The merged data is written back as objects of
about the target size, but a run of values with the same key is never split
across objects, so an object holding many equal keys may exceed the target.

For a table without a sort key, key ranges have no meaning, so compaction
instead packs objects holding fewer than half the target number of values
into larger objects that fit within the target.  Larger objects are left
as is.

Each pass leaves objects that a following pass won't compact again, so
repeated passes over an unchanged table do no work.

If the `-monitor` option is specified and the database is
[configured](#database-connection)
via service connection, `super db manage` will run continuously and perform updates
as needed.  By default a check is performed once per minute to determine if
updates are necessary.  The `-interval` option may be used to specify an
alternate check frequency as a duration, e.g., `90s`, `1h30m`, or `1day`.

If `-monitor` is not specified, a single maintenance pass is performed on the
database.

By default, maintenance tasks are performed on all tables in the database.  The
`-table` option may be specified one or more times to limit maintenance tasks
to a subset of tables listed by name.

The output from `manage` provides a per-table summary of the maintenance
performed, including a count of `objects_compacted`.

As an alternative to running `manage` as a separate command, the `-manage`
option is also available on the [serve](#super-db-serve) sub-command to have maintenance
tasks run at the specified interval by the service process.

### super db mcp

```
super db mcp [options] <path>
```
* `-include` directory of SuperSQL source files that queries may include
* `-log.devmode` development mode (if enabled dpanic level logs will cause a panic)
* `-log.filemode` logger file write mode (values: append, truncate, rotate)
* `-log.level` logging level
* `-log.path` path to send logs (values: stderr, path in file system)
* `-message` default commit message for loads
* `-meta` default application metadata for loads
* `-readonly` reject queries that modify the database and disable loading
* `-user` default user name for the commit messages of loads
* [Global](options.md#global)

The `mcp` command runs a [Model Context Protocol](https://modelcontextprotocol.io)
(MCP) server so that an AI agent can query and load a database.  The required
`path` argument is the storage path of the database to serve.  Like
[serve](#super-db-serve), the command is a service for the database, so any
previously attached database is not relevant to this command.

To serve MCP to agents alongside other clients of a running service, use the
`-mcp` option of [serve](#super-db-serve) instead.

The server uses the MCP stdio transport, i.e., it reads JSON-RPC requests
from standard input and writes responses to standard output, so an agent
typically runs it as a subprocess (and logs go to standard error by default).
For example, to add a database to Claude Code:
```
claude mcp add superdb -- super db mcp /path/to/db
```
or, for an agent configured with JSON,
```
{
  "mcpServers": {
    "superdb": {
      "command": "super",
      "args": ["db", "mcp", "/path/to/db"]
    }
  }
}
```

The server provides these tools:
* `query` runs a SuperSQL query and returns up to `limit` values (default 1000)
in JSON or, with format `sup`, in [SUP](../formats/sup.md), which preserves
SuperDB's types (e.g., timestamps, durations, IP addresses, and named types)
that JSON loses, in `csv` or `tsv` with a header line, in `table`, i.e., columns
aligned for reading (these three require records with the same fields, e.g., by
appending `| fuse` to the query), or in `line`, i.e., each string as is,
and, with `structured` and format `json`, returns the results as MCP structured
content, i.e., an object `{"values":[...],"count":N,"truncated":false}`, for
clients that process results as data (since the results are held in memory and
sent twice, a small limit is best),
* `list_tables` lists the database's tables sorted by name,
* `describe_table` returns a table's declared type or, if it has none,
the superfused type of its data computed from the types of its data
objects, which shows where the data's types vary (e.g.,
`{a:int64,b:super(string|missing)}` means `b` is absent from some values),
or, with form `fused`, the type without super types,
* `health` checks that the database is readable and returns the status, the
SuperDB version, whether the server is read-only, and the number of tables,
* `load` loads a file (by path or S3 URI) or inline text data in format `json`,
`sup`, `csv`, `tsv`, `line` (a string per line), or `zeek`, or detected with `auto`
(the default), into a table and commits it, which is much faster than formatting the data as an `INSERT INTO`
query (with format `csv`, `delim` sets a field delimiter other than a comma, e.g., `;`),
* `create_table` creates a table, optionally with a type to which loaded values
are cast and a sort key (like [create](#super-db-create)), and
* `drop_table` drops a table and deletes all of its data.

A query may modify the database (e.g., with `INSERT INTO` or `CREATE TABLE`)
unless `-readonly` is given, in which case such a query is rejected and the
`load`, `create_table`, and `drop_table` tools are not available.

The `-include` option names a directory of SuperSQL source files, e.g., shared
[constant](../super-sql/declarations/constants.md),
[function](../super-sql/declarations/functions.md), and
[operator](../super-sql/declarations/operators.md) declarations, that the
`include` argument of the `query` tool may name, like the [`-I`](options.md#query) option of
[super](super.md) but on the server.  The text of the included files, in the
order given, precedes the query so the query may use what they declare.  For
example, with a file `lib/common.spq` containing
```
fn greet(name): "hello " || name
```
the server started with
```
super db mcp -include lib /path/to/db
```
runs a `query` with arguments
```
{"query": "values greet(\"world\")", "include": ["common.spq"]}
```
whose result is `"hello world"`.  For clients whose forms make arrays awkward,
`include` may also be a string of names separated by commas.  A name is relative
to the include directory and may name a file in a subdirectory (e.g.,
`autotask/extract.spq`), but a name that is absolute, contains `..`, or resolves
outside the directory through a symbolic link is rejected, so a client can't read
other files on the server.  The server's instructions and the `include`
argument's description list the directory's `.spq` files, which the argument's
schema also gives as the allowed values of its items (an `enum`), so a client
may offer them as choices.  (The list is a snapshot, so a client sees a file
added later when it lists the tools again.  When there are more than 50 files,
they aren't listed.)  The included files
are subject to `-readonly` like the query, so a file that modifies the database
(e.g., with the `load` operator) is rejected.  Keeping shared declarations on the
server also keeps any secrets they hold (e.g., API credentials in HTTP headers)
out of the clients' queries.

### super db merge

```
super db merge -use logs@updates <branch>
```
* `-f` force merge of main into a target (default "false")
* `-use <committish>` commit to use, i.e., table, table@branch, or table@commit
* [Global](options.md#global)
* [Database](options.md#database)
* [Output](options.md#output)
* [Commit](options.md#commit)

Data is merged from one branch into another with the `merge` command, e.g.,
```
super db merge -use logs@updates main
```
where the `updates` branch is being merged into the `main` branch
within the `logs` table.

A merge operation finds a common ancestor in the commit history then
computes the set of changes needed for the target branch to reflect the
data additions and deletions in the source branch.
While the merge operation is performed, data can still be written concurrently
to both branches and queries performed and everything remains transactionally
consistent.  Newly written data remains in the
branch while all of the data present at merge initiation is merged into the
parent.

This Git-like behavior for a database provides a clean solution to
the live ingest problem.
For example, data can be continuously ingested into a branch of `main` called `live`
and orchestration logic can periodically merge updates from branch `live` to
branch `main`, possibly [compacting](#super-db-manage) data after the merge
according to configured policies and logic.

### super db rename

```
super db rename <existing> <new-name>
```
* [Global](options.md#global)
* [Database](options.md#database)
* [Output](options.md#output)

The `rename` command assigns a new name `<new-name>` to an existing
table `<existing>`, which may be referenced by its ID or its previous name.
The new name must follow the [name rules](#folders), and renaming a table
may move it into or out of a [folder](#folders), e.g.,
`super db rename events netflow/events`.

### super db revert

```
super db revert committish
```
* `-use <committish>` commit to use, i.e., table, table@branch, or table@commit
* [Global](options.md#global)
* [Database](options.md#database)
* [Query](options.md#query)
* [Output](options.md#output)
* [Commit](options.md#commit)

The `revert` command reverses the actions in a commit by applying the
inverse steps in a new commit to the tip of the indicated branch.  Any
data loaded in a reverted commit remains in the database but no longer
appears in the branch. The new commit may recursively be reverted by an
additional revert operation.

### super db serve

```
super db serve [options] <path>
```

* `-auth.audience` [Auth0](https://auth0.com/) audience for API clients (will be publicly accessible)
* `-auth.clientid` [Auth0](https://auth0.com/) client ID for API clients (will be publicly accessible)
* `-auth.domain` [Auth0](https://auth0.com/) domain (as a URL) for API clients (will be publicly accessible)
* `-auth.enabled` enable authentication checks
* `-auth.jwkspath` path to JSON Web Key Set file
* `-cors.origin` CORS allowed origin (may be repeated)
* `-defaultfmt` default response format (default "sup")
* `-l [addr]:port` to listen on (default ":9867")
* `-log.devmode` development mode (if enabled dpanic level logs will cause a panic)
* `-log.filemod` logger file write mode (values: append, truncate, rotate)
* `-log.level` logging level
* `-log.path` path to send logs (values: stderr, stdout, path in file system)
* `-manage duration` when positive, run database maintenance tasks at this interval
* `-mcp` serve the Model Context Protocol (MCP) for AI agents at `/mcp`
* `-mcp.include` directory of SuperSQL source files that `/mcp` queries may include (implies `-mcp`)
* `-mcp.readonly` make the `/mcp` endpoint read-only (implies `-mcp`)
* `-rootcontentfile` file to serve for GET /
* [Global](options.md#global)
* [Database](options.md#database)

The `super db serve` command runs continuously and services
SuperDB API requests on the interface and port
specified by the `-l` option, executes the requests, and returns results.
The required `path` argument is the storage path of the
database to serve. Any previously attached database is not relevant
to this command.

The `-log.level` option controls log verbosity.  Available levels, ordered
from most to least verbose, are `debug`, `info` (the default), `warn`,
`error`, `dpanic`, `panic`, and `fatal`.  If the volume of logging output at
the default `info` level seems too excessive for production use, `warn` level
is recommended.

The `-manage` option enables the running of the same maintenance tasks
normally performed via the [manage](#super-db-manage) sub-command.

The `-mcp` option adds a [Model Context Protocol](https://modelcontextprotocol.io)
(MCP) endpoint at `/mcp` using the MCP Streamable HTTP transport, so AI agents can
use the service's database alongside other API clients.  It provides the same
tools as [mcp](#super-db-mcp) and requires the same authentication as the rest of
the API.  With `-mcp.readonly`, the endpoint rejects queries that modify the
database and has no `load`, `create_table`, or `drop_table` tool while the rest
of the API is unaffected.  With `-mcp.include`, the `query` tool's `include`
argument may name SuperSQL source files in the given directory (see
[mcp](#super-db-mcp)).  To
prevent DNS rebinding attacks, a request from a web page (i.e., with an `Origin`
header) is accepted only from an origin allowed by `-cors.origin`.  For example,
to add the endpoint to Claude Code:
```
claude mcp add --transport http superdb http://localhost:9867/mcp
```

### super db use

```
super db use [ <committish> ]
```
* [Global](options.md#global)
* [Database](options.md#database)

The `use` command sets the working branch to the indicated committish.
When run with no argument, it displays the working branch and
[database connection](#database-connection).

Setting these values allows commands like load, rebase, merge, etc. to function without
having to specify the working branch.  The branch specifier may also be
a commit ID, in which case you enter a headless state and commands
like load that require a branch will report an error.

The use command is like "git checkout" but there is no local copy of
the database.  Rather, the local HEAD state influences commands as
they access the database.

The table must be the name or ID of an existing table.  The branch must be
the name of an existing branch or a commit ID.

Any command that relies upon HEAD can also be run with the `-use` option
to refer to a different HEAD without executing an explicit `use` command.
While the use of HEAD is convenient for interactive CLI sessions,
automation and orchestration tools are better off hard-wiring the
HEAD references in each database command via `-use`.

The `use` command merely checks that the branch exists and updates the
file ~/.super_head.  This file simply contains a pointer to the HEAD branch
and thus provides the default for the `-use` option.  This way, multiple working
directories can contain different HEAD pointers (along with your local files)
and you can easily switch between windows without having to continually
re-specify a new HEAD.  Unlike Git, all the committed table data remains
in the database and is not copied to this local directory.

For example,
```
super db use logs
```
provides a "table-only" committish that sets the working branch to `logs@main`.

If an `@branch` or commit ID are given without a table prefix, then the table of
the committish previously in use is presumed.  For example, if you are on
`logs@main` then run this command:
```
super db use @test
```
then the working branch is set to `logs@test`.

To specify a branch in another table, simply prepend
the table name to the desired branch:
```
super db use othertable@otherbranch
```
This command stores the working branch in `$HOME/.super_head`.

### super db vacate

```
super db vacate [options] [timestamp]
```
**Options**
* `-use <committish>` commit to use, i.e., table, table@branch, or table@commit
* [Global](options.md#global)
* [Database](options.md#database)
* [Output](options.md#output)
* [Commit](options.md#commit)

The `vacate` command truncates a table's commit history by removing old commits.

If `-use` is specified, all commits timestamped older than that of the
given committish will be deleted. If the optional `timestamp` argument is
supplied, all commits older than that timestamp will be deleted. The timestamp
is in RFC 3339 format, e.g., `2024-01-01T00:00:00Z`. If neither `-use` nor
`timestamp` is given, only the most recent commit in the history will be kept
and all others deleted.

**DANGER ZONE.** Once the table's commit history has been truncated and old
commits are deleted, they cannot be recovered.  You must confirm that you want
to remove the commits to proceed.  The `-f` option can be used to force
removal without confirmation.  The `-dryrun` option may also be used to see a
summary of how many commits would be removed by a `vacate` but without
removing them.

### super db vacuum

```
super db vacuum [ options ]
```
* `-dryrun` run vacuum without deleting anything
* `-f` do not prompt for confirmation
* `-use <committish>` commit to use, i.e., table, table@branch, or table@commit
* [Global](options.md#global)
* [Database](options.md#database)
* [Output](options.md#output)

The `vacuum` command permanently removes underlying data objects that have
previously been subject to a [delete](#super-db-delete) sub-command.

**DANGER ZONE.** You must confirm that you want to remove
the objects to proceed.  The `-f` option can be used to force removal
without confirmation.  The `-dryrun` option may also be used to see a summary
of how many objects would be removed by a `vacuum` but without removing them.
