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

A type name can't contain `.`, which separates a type's
[scope](#scopes-and-versions) from its name.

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
to new named types, or be written with its types in scopes.

## Scopes and Versions

Data may have types that belong to a [scope](../../formats/model.md#31-scopes),
e.g., `acme.com/billing`, where a name isn't immutable but may have any number
of [versions](../../formats/model.md#32-versions).
Types in a scope are declared in [SUP](../../formats/sup.md#28-scope-declarations)
or [BSUP](../../formats/bsup.md) data and can't yet be declared or referred
to by name in a query, except for the types of an
[imported package](../declarations/imports.md#members).

Each version is a type of its own, so data with different versions of a type
can be read and processed together, e.g.,
```mdtest-spq
# spq
count() by typeof(this) | sort count
# input
scope billing="acme.com/billing"
type billing.User@1={id:int64}
{id:1}::billing.User
type billing.User@2={id:int64,email:string}
{id:2,email:"b@example.com"}::billing.User@2
{id:3}::billing.User@1
# expected output
scope billing="acme.com/billing"
type billing.User@2={id:int64,email:string}
{typeof:<billing.User>,count:1}
type billing.User@1={id:int64}
{typeof:<billing.User@1>,count:2}
```
The function [nameof](../functions/types/nameof.md) returns the name of such a
type without its scope or version.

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
