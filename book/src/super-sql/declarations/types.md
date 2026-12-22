# Types

Named types are declared with the syntax
```
type <id> = <type>
```
where `<id>` is an [identifier](../queries.md#identifiers) and `<type>` is a [type](../types/intro.md).
This creates a new type with the given name in the type system.

Type declarations must appear in the declaration section of a [scope](../queries.md#scope).

The declarations of a scope are bound together, so a type declaration may
refer to other named types declared in the same scope in any order, to types
declared in an ancestor scope, and to itself.  Thus, recursive and mutually
recursive types may be declared, e.g., a linked list
```
type List = {val:string,next?:List}
```
or the type of any JSON value
```
type JSON = float64 | bool | string | null | [JSON] | map{string:JSON}
```

A named type is [immutable](../types/named.md#immutable-names), so
a name may not be declared as two different types, and input data may not
define a named type that conflicts with a type declaration, which causes an
error.

## Type Queries

A type declaration may also bind a name to a type computed by a query,
which has the form
```
type <id> = ( <query> )
```
where `<query>` is any [query](../queries.md) that produces a single
[type value](../types/type.md).  The query is run when the query that
contains the declaration is compiled, so it may read data, e.g., to declare
the [fused type](../../type-fusion.md) of a file:
```mdtest-command
echo '{x:1} {x:2,y:"foo"}' > a.sup
super -s -c 'type T = (from a.sup | fuse(this)) values <T>'
```
```mdtest-output
type T={x:int64,y:string|missing}
<T>
```
A type query may refer to other declared types.

Types can also be bound to identifiers without creating a named type using a
[constant](constants.md) declaration binding the name to a [type value](../types/type.md).

## Examples

---

_Cast integers to a network port type_

```mdtest-spq
# spq
type port=uint16
values this::port
# input
80
# expected output
type port=uint16
80::port
```

---

_Cast integers to a network port type calling `cast` with a type value_

```mdtest-spq
# spq
type port=uint16
values cast(this, <port>)
# input
80
# expected output
type port=uint16
80::port
```

---

_Override binding to type name with `this`_

```mdtest-spq
# spq
type foo=string
values cast(x, foo), cast(x, this.foo)
# input
{x:1,foo:<float64>}
{x:2,foo:<bool>}
# expected output
type foo=string
"1"::foo
1.
"2"::foo
true
```

---

_A type name argument to `cast` in the form of a string is independent of type declarations_

```mdtest-spq
# spq
type foo=int64
values {str:cast(this, 'foo'), named:cast(this, foo)}
# input
1
2
# expected output
type foo=int64
{str:1::foo,named:1::foo}
{str:2::foo,named:2::foo}
```

---

_Bind a name to a type without creating a named type_

```mdtest-spq
# spq
const foo=<string>
values cast(this, foo)
# input
1
2
# expected output
"1"
"2"
```
