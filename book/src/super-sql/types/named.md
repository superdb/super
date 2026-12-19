# Named Types

A named type provides a means to bind a symbolic name to a type
and conforms to the
[named type](../../formats/model.md#3-named-type)
in the ADM.
The named type [syntax](../../formats/sup.md#258-named-type)
follows that of [SUP format](../../formats/sup.md), i.e.,
a named type has the form
```
type <name>=<type>
```
where `<name>` is an identifier or string and `<type>` is any type.

Named types may be defined
* with a [type](../declarations/types.md) declaration,
* with a [cast](../expressions/cast.md) to a type name given as a string, e.g.,
  `cast(this, "port")`, or with the
  [named_type](../functions/types/named_type.md) function, or
* by the input data, as named types in super-structured data are
  self describing.

For example, named types can be declared with a type statement, e.g.,
```
type port = int16
values 80::port
```
produces the value `80::port` as above.

When named types are defined in the input data, there is no need to declare
their type in a query.  In this case, a SuperSQL expression may refer to the
type by the name that simply appears to the runtime as a side effect of
operating upon the data.

A named type is a distinct type from its underlying type, e.g., a value of type
`port` and a value of type `int16` don't have the same type, so a named type
can tell apart values that have the same structure but different meanings.
A named type may refer to itself, so recursive types may be defined
(see [type declarations](../declarations/types.md)).

## Immutable Names

The binding of a name to a type is _immutable_: within a query and the data
it processes, a name refers to one type throughout and may not be redefined
as a different type.  Declaring a name again with a different type, whether
in the query, in the input data, or with a cast, is an error, e.g.,
```mdtest-spq
# spq
type named={x:int64}
values cast(this, "named")
# input
{x:1}
"foo"
# expected output
type named={x:int64}
{x:1}::named
error("type \"named\" redefined")
```
Because names are immutable, a type name has the same meaning wherever it
appears, so the meaning of data that refers to a name never depends on which
of several definitions happened to be in effect.  Data that uses the same
name for different types must be given different names, e.g., by casting it
to new named types.

## Examples

---

_Filter on a type name defined in the input data_

```mdtest-spq
# spq
type foo=int64
where typeof(this)==<foo>
# input
type foo=int64
1::foo
type bar=int64
2::bar
3::foo
# expected output
type foo=int64
1::foo
3::foo
```

---

_Emit a type name defined in the input data_

```mdtest-spq
# spq
values <foo>
# input
type foo=int64
1::foo
# expected output
type foo=int64
<foo>
```
