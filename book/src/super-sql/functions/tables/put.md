# put

add a row to a table if its primary key is absent

## Synopsis

```
put(table, row: any) -> ref
```

## Description

The `put` function adds `row` to `table` if the table has no row with
`row`'s primary key and returns a [ref](../../types/ref.md) to the row,
i.e., the key with a ref type for the table.  If the table already has a row
with the key, `put` changes nothing and still returns the ref.
[deref](deref.md) returns the row that a ref refers to.
A table's primary key is its primary sort key (see [Tables](intro.md)).
A row without the key is an error.

The `table` argument is as for [get](get.md) except that it must name a
branch, not a commit.  `put` writes to the `main` branch unless the table
argument names another branch.

Since a row is skipped when its key is present, `put` suits a table whose
key determines its row, e.g., a hash of the row's content, as when repeated
values are stored once in a table and referenced elsewhere by refs.
`put` doesn't replace a row with a new value for an existing key.

The rows a query puts are buffered, deduplicated by key, and committed to
the branch together when the query's output is done.  If the query also
loads data into a table with [load](../../operators/load.md), they're
committed just before that load, so the loaded data never refers to keys
that aren't committed.  [get](get.md) sees the rows a query puts into the
same branch right away.  If the query fails, nothing it puts is committed.

`put` changes a table, so it can't be used in a
[constant](../../declarations/constants.md) expression.

## Examples

```mdtest-command
super db -q init example
super db -attach example -q create -orderby k msgs
super db -attach example -q create -orderby id traces
super db -attach example -f line -c 'from :tables | values name | sort'
```

The database then has the empty tables

```mdtest-output
msgs
traces
```

_Put rows, skipping a duplicate key, and dereference the refs that put returns_
```mdtest-command
super db -attach example -s -c '
  values {k:"a",content:"hello"}, {k:"a",content:"again"}, {k:"b",content:"world"}
  | values deref(put(msgs, this))?.content
'
super db -attach example -s -c 'from msgs'
```
=>
```mdtest-output
"hello"
"hello"
"world"
{k:"a",content:"hello"}
{k:"b",content:"world"}
```

_Store the messages of a trace once in `msgs` and load the trace with refs to them_
```mdtest-command
super db -attach example -c '
  values {id:1, msgs:["hi","there","hi"]}
  | values {id, msgs:[unnest msgs | values put(msgs, {k:this, content:this})]}
  | load traces
' > /dev/null
super db -attach example -s -c '
  from traces
  | values [unnest msgs | values deref(this)?.content]
'
```
=>
```mdtest-output
["hi","there","hi"]
```
