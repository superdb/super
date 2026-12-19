# downcast

convert a value to a subtype

## Synopsis

```
downcast(val: any, target: type) -> any
```

## Description

The `downcast` function is the inverse of [upcast](upcast.md) and converts a
value `val` from its type to the type `target`, a subtype of `val`'s type as
defined for `upcast`.
Like `upcast`, it does not perform any type coercion, e.g.,
`downcast(1, <int32>)` is an error.

Applied to `val` and to each value within it:
* a union value becomes a value of its member type when `target` is that type,
  or a value of a narrower union when `target` is a union of some of its
  member types,
* a record keeps only the fields of `target`, in the order of `target`,
* the elements of an array or set and the keys and values of a map are
  downcast to the element, key, and value types of `target`,
* the value of an option becomes a plain value when `target` isn't an option
  type,
* an enum value becomes the value with the same symbol in `target`, and
* a [super value](../../types/super.md) becomes the value it represents when
  `target` is its subtype.

If an error is encountered, the result is a structured error whose message
names the type that a value couldn't be converted to and whose `on` field
holds that value.

A value [fused](../../../type-fusion.md#plain-fusion) by the
[fuse](../../operators/fuse.md) operator has been upcast to the fused type,
so `downcast` can recover the original value given its original type, e.g.,
a type saved with [typeof](typeof.md) before fusing.  This recovers what
[defuse](defuse.md) can't, such as a union value or the order of a record's
fields.  A super value carries its original type as its subtype, so
[superdefuse](superdefuse.md) recovers original values by downcasting each
super value to its subtype.

To get the value of a union member of a given type, and `none` rather
than an error when the union value has another type, use a
[type assertion](../../expressions/type-assertions.md), e.g., `x.(int64)`.

## Examples

---

_Downcast a union value to a member type_

```mdtest-spq {data-layout="stacked"}
# spq
values {input:this, int:downcast(this, <int64>)}
# input
1::(int64|string)
"a"::(int64|string)
# expected output
{input:1::(int64|string),int:1}
{input:"a"::(int64|string),int:error({message:"downcast: type mismatch to int64",on:"a"})}
```

---

_Downcast a record to a subtype_

```mdtest-spq
# spq
values downcast(this, <{a:int64}>)
# input
{a:1::(int64|string),b:"x"}
# expected output
{a:1}
```

---

_Recover fused values from their original types_

```mdtest-spq {data-layout="stacked"}
# spq
values {type:typeof(this), value:this}
| fuse
| values {defused:defuse(value), downcast:downcast(value, type)}
# input
{a:1::(int64|string),b:"x"}
{b:"y",a:2}
# expected output
{defused:{a:1,b:"x"},downcast:{a:1::(int64|string),b:"x"}}
{defused:{a:2,b:"y"},downcast:{b:"y",a:2}}
```
