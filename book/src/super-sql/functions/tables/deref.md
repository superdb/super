# deref

return the table row that a ref refers to

## Synopsis

```
deref(ref: any) -> any
```

## Description

The `deref` function returns the row of a table that `ref`, a
[ref](../../types/ref.md), refers to, i.e., the row whose primary key is
`ref`'s key, or `none` if the table has no such row.  If more than one row
has the key, which of them is returned is undefined (see [Tables](intro.md)),
and it may differ between `deref` calls in a query.  The table is the one
whose ID is in `ref`'s type, and `deref` reads its `main` branch as of one
commit, the latest when the query is compiled or when it first reads the
table, which is the commit the query's
[put](put.md) calls check when they put rows into `main`.  Rows that the
query puts into `main` are seen right away, so `deref` of a ref returned by
`put` returns its row.

`ref` may be a ref to any table, so `deref` works on refs whose tables
aren't known when the query is compiled (e.g., refs loaded from data).
Like [get](get.md), `deref` loads table data lazily and caches what it reads
until the query ends.

An option is dereferenced by its value, a none (or an option none) is none,
a value of a
named type by its underlying value, and a null or an error is returned as is.
A value that's not a ref is an error (reported when the query is compiled if
its type is known), as is a ref to a table that doesn't exist (e.g., one that
has been dropped).

A [where](../../operators/where.md) that tests only the row a ref refers to,
as in `where grep("cancel", deref(r)?.msg)`, is run as a semi-join when `r`'s
refs are to one table and the test isn't true for a ref without a row: the
table is searched once for the keys of the rows that pass the test, and each
ref is tested by its key rather than dereferenced.  A test isn't run this way
if
* the refs' key type isn't an integer, duration, timestamp, bool, bytes, string
  or type, or the table's key is in a field of a value that may not be a record,
* the test calls a recursive function or a volatile one (e.g., `now`, `uuid`
  or `get`), whether directly or in the body of another function,
* the test applies `typeof`, `supertypeof`, `is`, `under` or `match` to the
  row or a part of it, or puts the row in a record, array, set or map,
* the query writes rows into the table with [put](put.md) or
  [load](../../operators/load.md), or
* the test is in a SQL `WHERE` or `HAVING` clause.

Since `deref` may return `none`, access a field of its result with `?.` or
supply a default with `??`.  To replace every ref in a value with its row,
use [resolve](resolve.md).

`deref` requires a database (e.g., [`super db`](../../../command/db.md)).

## Examples

```mdtest-command
super db -q init example
super db -attach example -q create -orderby k msgs
super db -attach example -q create -orderby id traces
super db -attach example -c '
  values {id:1, msgs:["hi","there","hi"]}
  | values {id, msgs:[unnest msgs | values put(msgs, {k:this, content:this})]}
  | load traces
' > /dev/null
super db -attach example -f line -c 'from traces | values typeof(msgs[0]) == typeof(put(msgs, {k:"hi",content:"hi"}))'
```
=>
```mdtest-output
true
```

The `msgs` field of the loaded trace holds refs to the rows of `msgs`, which
have the same type as the refs that `put` returns.

_Dereference refs_
```mdtest-command
super db -attach example -s -c '
  from traces
  | values [unnest msgs | values deref(this)?.content]
'
```
=>
```mdtest-output
["hi","there","hi"]
```

_Dereference a ref returned by put in the same query_
```mdtest-command
super db -attach example -s -c 'values deref(put(msgs, {k:"new",content:"new"}))'
```
=>
```mdtest-output
{k:"new",content:"new"}
```
