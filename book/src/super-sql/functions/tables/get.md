# get

look up a table row by its primary key

## Synopsis

```
get(table, key: any) -> any
```

## Description

The `get` function returns the row of `table` whose primary key is `key`
or `none` if there is no such row.
A table's primary key is its primary sort key
(see [Tables](intro.md)), and a key matches a row's key only if their types
and values are the same, except that a [ref](../../types/ref.md) matches as
its key.
If more than one row has the key, which of them is returned is undefined
(see [Tables](intro.md)).

The `table` argument names a table that's resolved when the query is compiled:
* a table name as an identifier or a string, e.g., `msgs` or `"msgs"`,
* a table ID as a uuid literal or a string, or
* a string of the form `"table@branch"` or `"table@commit"`,
  where `table` is a name or ID and `commit` is a commit ID.

`get` reads the `main` branch unless the table argument names another branch
or a commit.  A branch is read as of its commit when the query starts.
Rows that the query puts into the same branch with [put](put.md) are seen by
`get` right away.

Since `get` may return `none`, access a field of its result with `?.` or
supply a default with `??`, e.g., `get(msgs, k)?.content ?? "unknown"`.

`get` loads table data lazily: it reads only the parts of the table that may
hold the keys it looks up (using the key ranges of the table's data objects
and the zone maps of their frames) and caches what it reads until the query
ends.  The cache isn't bounded, so a query that looks up keys from much of a
large table keeps much of it in memory.

## Examples

```mdtest-command
super db -q init example
super db -attach example -q create -orderby k msgs
echo '{k:"a",content:"hello"} {k:"b",content:"world"}' |
  super db -attach example load -q -use msgs -
super db -attach example -s -c 'from msgs'
```

The `msgs` table then holds the rows

```mdtest-output
{k:"a",content:"hello"}
{k:"b",content:"world"}
```

_Look up a row and a field of a row_
```mdtest-command
super db -attach example -s -c '
  values get(msgs, "a"), get(msgs, "b")?.content
'
```
=>
```mdtest-output
{k:"a",content:"hello"}
"world"
```

_Look up keys from the input, with a default for a missing key_
```mdtest-command
super db -attach example -s -c '
  values {k:"b"}, {k:"x"}
  | values {k, content:get(msgs, k)?.content ?? "unknown"}
'
```
=>
```mdtest-output
{k:"b",content:"world"}
{k:"x",content:"unknown"}
```

_Read a branch_
```mdtest-command
super db -attach example branch -q -use msgs dev
echo '{k:"a",content:"on dev"}' |
  super db -attach example load -q -use msgs@dev -
super db -attach example -s -c '
  values get("msgs@dev", "a")?.content, get(msgs, "a")?.content
'
```
=>
```mdtest-output
"on dev"
"hello"
```
