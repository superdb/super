# resolve

replace the refs in a value with their rows

## Synopsis

```
resolve(val: any) -> any
```

## Description

The `resolve` function returns `val` with each [ref](../../types/ref.md) in
it replaced by the row of the table it refers to, wherever the ref is in
`val` (e.g., in a record field, an array, a map, or an option).  As for
[deref](deref.md), a ref resolves to the row of its table's `main` branch,
and rows that the query has [put](put.md) into `main` are seen right away.
A ref whose table has no row with its key is replaced by an error, so
arrays keep their lengths and missing rows are visible.

Refs in the rows that `resolve` returns aren't resolved, so
`resolve(resolve(val))` resolves two levels of refs.

A value without refs is returned as is.  A value of a named type with refs
is replaced by its resolved underlying value, since the type of a resolved
value differs from that of its refs.  An option none of a ref type is
returned as is unless it's resolved together with option values that
have rows.

The type of `resolve(val)` is the type of `val` with each ref type replaced
by the type of its table's rows, so expressions on the result are checked
like expressions on the rows.

`resolve` requires a database (e.g., [`super db`](../../../command/db.md)).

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
super db -attach example -s -c 'from traces | values typeof(msgs) == typeof([put(msgs, {k:"hi",content:"hi"})])'
```
=>
```mdtest-output
true
```

The `msgs` field of the loaded trace is an array of refs to the rows of
`msgs`.

_Resolve the refs in a value_
```mdtest-command
super db -attach example -s -c 'from traces | values resolve(this)'
```
=>
```mdtest-output
{id:1,msgs:[{k:"hi",content:"hi"},{k:"there",content:"there"},{k:"hi",content:"hi"}]}
```

_Expressions on the result are checked against the rows' type_
```mdtest-command
super db -attach example -s -c 'from traces | values [unnest resolve(msgs) | values content]'
```
=>
```mdtest-output
["hi","there","hi"]
```
