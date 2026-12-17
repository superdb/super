# is

test a value's type

## Synopsis

```
is(val: any, t: type) -> bool
```

## Description

The `is` function returns true if the argument `val` has type `t` by the
same rules as the [type assertion](../../expressions/type-assertions.md)
`val.(t)`.  In particular, a [union](../../types/union.md) value has the type
of its member, an [option](../../types/option.md) value has the type of its
some value, and a value whose type is a member of the union type `t` has
type `t`.  Unlike a type assertion, which passes an error through, `is` is
false for an error unless `t` is the error's type.

To compare only the type of `val` itself, use `typeof(val)==t`.

## Examples

---

_Test simple types_

```mdtest-spq
# spq
values {yes:is(this, <float64>),no:is(this, <int64>)}
# input
1.
# expected output
{yes:true,no:false}
```

---

_Test for a given input's record type or "shape"_

```mdtest-spq
# spq
values is(this, <{s:string}>)
# input
{s:"hello"}
# expected output
true
```

---

_A union value has the type of its member_

```mdtest-spq
# spq
values {value:this, int64:is(this, <int64>)}
# input
1
1::(int64|string)
"a"::(int64|string)
# expected output
{value:1,int64:true}
{value:1::(int64|string),int64:true}
{value:"a"::(int64|string),int64:false}
```

---

_Select the values of one variant of a sum type_

```mdtest-spq
# spq
type Circle={radius:int64}
where is(this, <Circle>)
# input
type Circle={radius:int64}
type Square={side:int64}
type Shape=Circle|Square
{radius:3}::Circle::Shape
{side:5}::Square::Shape
{radius:7}::Circle::Shape
# expected output
type Circle={radius:int64}
type Square={side:int64}
type Shape=Circle|Square
{radius:3}::Circle::Shape
{radius:7}::Circle::Shape
```

---

_A filter that keeps one member of a union lets the query use that member's fields_

```mdtest-spq
# spq
where is(shape, <Circle>) | values shape.radius
# input
type Circle={radius:int64}
type Square={side:int64}
type Shape=Circle|Square
{id:1,shape:{radius:3}::Circle::Shape}
{id:2,shape:{side:5}::Square::Shape}
{id:3,shape:{radius:7}::Circle::Shape}
# expected output
3
7
```

---

_A value of a member type of a union type has the union type_

```mdtest-spq
# spq
type Circle={radius:int64}
type Square={side:int64}
type Shape=Circle|Square
values {value:this, shape:is(this, <Shape>)}
# input
type Circle={radius:int64}
{radius:3}::Circle
{side:5}
# expected output
type Circle={radius:int64}
{value:{radius:3}::Circle,shape:true}
{value:{side:5},shape:false}
```

---

_If you test a named type with its underlying type, the types are different,
but if you use the type name or typeof and under functions, there is a match_

```mdtest-spq
# spq
values is(this, <{s:string}>)
# input
type foo={s:string}
{s:"hello"}::foo
# expected output
false
```

---

```mdtest-spq
# spq
type foo={s:string}
values is(this, <foo>)
# input
type foo={s:string}
{s:"hello"}::foo
# expected output
true
```

---

_To test the underlying type, just use `==`_

```mdtest-spq
# spq
values under(typeof(this))==<{s:string}>
# input
type foo={s:string}
{s:"hello"}::foo
# expected output
true
```
