# kind

return a value's type category

## Synopsis

```
kind(val: any) -> string
```

## Description

The `kind` function returns the category of the type of `val` as a string,
which is one of:
* "primitive" for a [primitive type](../../../formats/model.md#1-primitive-types),
  such as `int64`, `string`, or `ip`, or
* "array", "enum", "error", "map", "option", "record", "set", "super", or
  "union" for a [complex type](../../../formats/model.md#2-complex-types) of
  that category.

If `val` is a type value, then the type category of the referenced type is
returned.  The kind of a [named type](../../types/named.md) is the kind of
its underlying type.  An optional field's type is an
[option type](../../../formats/model.md#29-option), so its value has kind
"option".  A value of a [super type](../../types/super.md) has the kind of
its subtype, so "super" comes only from a type value that refers to a super
type, such as the result of [`supertypeof`](supertypeof.md).

## Examples

---

_A primitive value's kind is "primitive"_

```mdtest-spq
# spq
values kind(this)
# input
1
"a"
10.0.0.1
# expected output
"primitive"
"primitive"
"primitive"
```

---

_A complex value's kind is its complex type category.  Try it on
these values of various complex types_

```mdtest-spq
# spq
values kind(this)
# input
{}
[]
set[]
map{}
1::(int64|string)
"hearts"::enum(hearts,diamonds,spades,clubs)
# expected output
"record"
"array"
"set"
"map"
"union"
"enum"
```

---

_An error has kind "error"_

```mdtest-spq
# spq
values kind(1/this)
# input
0
# expected output
"error"
```

---

_An optional field's value has kind "option"_

```mdtest-spq
# spq
values kind(y)
# input
{x:1,y?:"a"}
# expected output
"option"
```

---

_A type's kind is the kind of the type_

```mdtest-spq
# spq
values kind(this)
# input
<{s:string}>
# expected output
"record"
```

---

_A named type's kind is the kind of its underlying type_

```mdtest-spq
# spq
values {val:this, kind:kind(this)}
# input
type port=uint16
80::port
type point={x:int64,y:int64}
{x:1,y:2}::point
# expected output
type port=uint16
{val:80::port,kind:"primitive"}
type point={x:int64,y:int64}
{val:{x:1,y:2}::point,kind:"record"}
```

---

_A value of a super type has the kind of its subtype, while the
super type itself has kind "super"_

```mdtest-spq
# spq
superfuse
| values {a, kind:kind(a), super_kind:kind(supertypeof(a))}
# input
{a:1}
{a:[1]}
# expected output
{a:1,kind:"primitive",super_kind:"super"}
{a:[1],kind:"array",super_kind:"super"}
```
