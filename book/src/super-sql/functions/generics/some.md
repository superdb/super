# some

wrap a value in an option

## Synopsis

```
some(val: any) -> any
```

## Description

The `some` function is inspired by the Rust language's `Some` and returns
`val` as an [option](../../types/option.md) whose value is
present, e.g., `some(1)` is a value of type `option(int64)`.  Such a value is
written `some(<value>)` in [SUP](../../../formats/sup.md#249-option-value).

An option in a record is an
[optional field](../../types/option.md#optional-fields), so `{a:some(x)}` is
a record with an optional field `a`.  Since the field assignments of
[cut](../../operators/cut.md) and [put](../../operators/put.md) have no syntax
for optional fields, `some` is how they assign one, e.g., `cut x:=some(y)`.  In a
[record expression](../../types/record.md#record-expressions), the field
`a?:x` is the same as `a:some(x)`.

`some` is useful where a value must be an option.  For example, an
[ordering comparison](../../expressions/comparisons.md#type-checking) of an
optional field with a value that isn't an option is an error until either the
option is handled, e.g., with `??` or [unwrap](unwrap.md), or the value is
wrapped with `some`.

If `val` is already an option, including the `none` of an option type, it's
returned unmodified, since an option can't hold another option.  An error is
also returned unmodified.  A plain [none](../../types/none.md#none) has no
type to make an option of, so `some(none)` is an error.  To get the `none`
of an option type, cast `none` to the type of the option's value, e.g.,
`none::int64`.

## Examples

---

_Wrap values in options, which are optional fields in a record_

```mdtest-spq
# spq
values {input:this, type:typeof(some(this)), value:some(this)}
# input
1
"a"
# expected output
{input:1,type:<option(int64)>,value?:1}
{input:"a",type:<option(string)>,value?:"a"}
```

---

_`a?:x` in a record expression is the same as `a:some(x)`_

```mdtest-spq
# spq
values {opt:{a?:this}, some:{a:some(this)}}
# input
1
# expected output
{opt:{a?:1},some:{a?:1}}
```

---

_Create an optional field with `cut`_

```mdtest-spq
# spq
cut a, b:=some(b)
# input
{a:1,b:"foo"}
# expected output
{a:1,b?:"foo"}
```

---

_Compare an optional field with a value that isn't an option_

```mdtest-spq
# spq
values {input:this, gt2:x > some(2)}
# input
{x?:1}
{x?:5}
{x?:none::int64}
# expected output
{input:{x?:1},gt2:false}
{input:{x?:5},gt2:true}
{input:{x?:none::int64},gt2:false}
```

---

_Options and errors are returned as is_

```mdtest-spq
# spq
values some(this)
# input
some(1)
none::int64
error("x")
# expected output
some(1)
none::int64
error("x")
```
