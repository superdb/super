# unwrap

extract the value of an option

## Synopsis

```
unwrap(val: any) -> any
```

## Description

The `unwrap` function is inspired by the Rust language pattern of the same
name and returns the value of an [option](../../../formats/model.md#29-option)
`val`, e.g., `unwrap(some(1))` is `1`.  It is the inverse of [some](some.md).

If `val` is the `none` of an option type, e.g., `none::int64`, it has no
value to return, so the result is an error with the message
"unwrap on none".  To replace `none` with a default value instead, use `??`,
e.g., `x ?? 0`.  [under](under.md) also returns the value of an option, but
returns a plain `none` rather than an error for the `none` of an option type.

If `val` isn't an option, it's returned unmodified.

An optional field holds an option, and until its `none` is handled, an
option can't be used in arithmetic, in an
[ordering comparison](../../expressions/comparisons.md#type-checking) with a
value that isn't an option, or as the argument of a function such as
[upper](../strings/upper.md).  `unwrap` turns an option into its value, so
it's useful where the option is known to hold one, e.g., after `none` has
been filtered out with `where x != none`.

## Examples

---

_Unwrap an optional field, or use `??` for a default value_

```mdtest-spq {data-layout="stacked"}
# spq
values {input:this, unwrapped:unwrap(x), or_zero:x ?? 0}
# input
{x?:1}
{x?:none::int64}
# expected output
{input:{x?:1},unwrapped:1,or_zero:1}
{input:{x?:none::int64},unwrapped:error({message:"unwrap on none",on?:none::int64}),or_zero:0}
```

---

_Do arithmetic on an optional field after filtering out none_

```mdtest-spq
# spq
where x != none | values {input:this, plus_one:unwrap(x)+1}
# input
{x?:1}
{x?:none::int64}
{x?:5}
# expected output
{input:{x?:1},plus_one:2}
{input:{x?:5},plus_one:6}
```

---

_Values that aren't options are returned as is_

```mdtest-spq
# spq
values unwrap(this)
# input
1
some(2)
"a"
# expected output
1
2
"a"
```
