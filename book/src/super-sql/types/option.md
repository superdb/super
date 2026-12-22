# Options

An _option_ is a value of a given type that is either present or absent,
much like
[`Option`](https://doc.rust-lang.org/std/option/) in Rust.

Options conform with the definition of the
[option type](../../formats/model.md#29-option) in the ADM and follow the
[syntax](../../formats/sup.md#2510-option-type) of options in the
[SUP format](../../formats/sup.md), i.e., an option type has the form
```
option( <type> )
```
where `<type>` is the type of the option's value, which may not itself be
an option type, `missing`, or `none`.

A present value, called _some_, is written
```
some( <value> )
```
and an absent value, called _none_, is written
```
none::<type>
```
where `<type>` is either the type of the option's value or the option type
itself, e.g., `none::int64` and `none::option(int64)` are the same value.

## Optional Fields

A record field whose type is an option type is an _optional field_ and is
written with a `?` after the field name, e.g., this record type has an
optional field `b`:
```
{a:int64,b?:string}
```
When the value of an optional field is none, the field is logically absent
but is still present in the record's type.  In a record value, a field
written as `<name>?:<value>` holds `some(<value>)` unless `<value>` is
already an option, e.g., these values
```
{a:1,b?:"foo"}
{a:2,b?:none::string}
```
both have the type `{a:int64,b?:string}`.

Optional fields let a single record type describe records that do and don't
have a field, so data with absent fields can still conform to one schema,
e.g., in a [table](../statements/create-table.md) or a Parquet file.

## Creating Options

Options are created by
* reading data with option values or optional fields,
* option literals as above,
* the [some](../functions/generics/some.md) function, which wraps a value in
  an option,
* casting a value to an option type, e.g., `1::option(int64)` is `some(1)`,
* casting [none](none.md) to a type `T` that isn't an option type, a union
  with `none`, or `missing`, e.g., `none::int64`, which is shorthand for the
  none of `option(int64)`,
* casting a record to a record type with optional fields, where a field that
  is absent from the record becomes none, and
* an optional field in a [record expression](record.md#record-expressions),
  e.g., `{a?:x}` is `{a:some(x)}`, where an option value is passed through
  as is.

The [optionize](../functions/types/optionize.md) function turns the
`missing|T` fields of a [fused type](../../type-fusion.md) into optional fields
of type `option(T)`.

For example, `ok()` turns a field that may be absent into `none`, and a cast
of `none` to `int64` gives the none of `option(int64)`, so this record
expression creates an optional field from a field that is present in only
some of the input:
```mdtest-spq
# spq
values {w?:x.ok()::int64}
# input
{x:1}
{y:1}
# expected output
{w?:1}
{w?:none::int64}
```

## Using Options

Unlike a plain [none](none.md#none), the none of an option type is a value
of its type: it doesn't disappear from records, arrays, sets, maps, or the
output of [values](../operators/values.md).  Reading an optional field
yields the option value itself:
```mdtest-spq
# spq
values b
# input
{b?:"foo"}
{b?:none::string}
# expected output
some("foo")
none::string
```

To get at the value inside of an option,
* `??` gives the value of a some and its right-hand side for a none,
* [unwrap](../functions/generics/unwrap.md) gives the value of a some and an
  error for a none, like `unwrap()` in Rust, and
* [under](../functions/generics/under.md) gives the value of a some and a
  plain `none` for a none, which then disappears as a plain `none` does.

For example,
```mdtest-spq
# spq
values a.b ?? 2
# input
{a:{b?:1}}
{a:{b?:none::int64}}
# expected output
1
2
```

Because an option might be none, the type checker requires that an option be
unwrapped before it is used as an operand of arithmetic and most other
operators, e.g., `a+1` is an error when `a` is an optional field but
`(a ?? 0) + 1` is fine.  The same goes for a condition, e.g., in a filter,
`where a` is an error when `a` is an optional bool but `where a ?? false` is
fine.

A few operations work on options directly:
* `==`, `!=`, and `in` compare an option with a value that isn't an option by
  its value, and the none of an option equals only `none`
  (see [comparisons](../expressions/comparisons.md#type-checking)),
* the ordering operators compare two options by their values,
* an option in a grouping key of [aggregate](../operators/aggregate.md) groups
  by its value, and its none forms a group whose key is absent, and
* [aggregate functions](../aggregates/intro.md) decide for themselves how to
  treat options and nones.

For example,
```mdtest-spq
# spq
values {x?:1},{x?:none::int64},{x?:1}
| count() by x
| sort this
# input

# expected output
{count:1}
{x:1,count:2}
```

## Assigning Optional Fields

The [field assignments](../operators/intro.md#field-assignment) of
[cut](../operators/cut.md), [put](../operators/put.md), and
[aggregate](../operators/aggregate.md) have no syntax for an optional field.
Instead, assign a value that is an option, e.g., with
[some](../functions/generics/some.md),
```
cut x:=some(y)
```
or with a cast to an option type, which also turns a plain `none` into the
option's none:
```mdtest-spq -dynamic
# spq
cut a:=x.ok()::option(int64),b:=x
# input
{x:1}
{y:1}
# expected output
{a?:1,b:1}
{a?:none::int64,b:error("no such field x")}
```
