# Refs

A _ref_ is a reference to a row of a [database](../../database/intro.md)
table, i.e., the value of the row's primary key with a type that names the
table.  Refs conform with the
[ref type](../../formats/model.md#4-ref-type) in the ADM and follow the
[syntax](../../formats/sup.md#2511-ref-type) of SUP, i.e., a ref type has
the form
```
ref(<table-id>,<type>)
```
where `<table-id>` is the UUID of the table and `<type>` is the type of the
table's primary key, which is its primary sort key (see
[Tables](../functions/tables/intro.md)).  A ref is written as its key
decorated with its ref type, e.g.,
```
0x0102::ref(01a2655e-0000-7000-8000-000000000000,bytes)
```
is a ref to the row whose key is `0x0102` of the table with ID
`01a2655e-0000-7000-8000-000000000000`.

Refs let a value refer to a row of a table instead of holding a copy of it,
e.g., the messages of a trace can be stored once in a table and referenced
by the traces that contain them.

## Creating Refs

Refs are created by
* the [put](../functions/tables/put.md) function, which puts a row into a
  table and returns a ref to it,
* casting a key to a ref type, e.g., `"a"::ref(<table-id>,string)`, and
* reading data with refs, e.g., from a table that rows with refs were loaded
  into.

## Using Refs

The [deref](../functions/tables/deref.md) function returns the row that a
ref refers to as of the head of the table's `main` branch, and the
[resolve](../functions/tables/resolve.md) function replaces every ref in a
value with its row.  Otherwise, like a
[named type](named.md), a ref acts as its key: refs compare, sort, and group
by their keys, an expression on a ref (e.g., a field of a record key) is an
expression on its key, a cast of a ref is a cast of its key, and
[get](../functions/tables/get.md) accepts a ref as its key.  Refs to
different tables or with keys of different types have different types, and
the [hash](../functions/generics/hash.md) of a ref includes its type, so it
differs from the hash of its key.

Formats without ref types (e.g., JSON, CSV, and Parquet) write a ref as its
key.

## Examples

_A ref acts as its key_

```mdtest-spq
# spq
values typeof(this), this == "a", this::string, this < "b"
# input
"a"::ref(01a2655e-0000-7000-8000-000000000000,string)
# expected output
<ref(01a2655e-0000-7000-8000-000000000000,string)>
true
"a"
true
```

---

_Refs group by their keys and keep their types_

```mdtest-spq
# spq
count() by this | sort this
# input
"a"::ref(01a2655e-0000-7000-8000-000000000000,string)
"b"::ref(01a2655e-0000-7000-8000-000000000000,string)
"a"::ref(01a2655e-0000-7000-8000-000000000000,string)
# expected output
{that:"a"::ref(01a2655e-0000-7000-8000-000000000000,string),count:2}
{that:"b"::ref(01a2655e-0000-7000-8000-000000000000,string),count:1}
```
