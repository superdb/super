# Nulls

The null type represents a type that has just one value:
the special value `null`.

In relational SQL, a null typically indicates an unknown value.
Unfortunately, this concept is overloaded as unknown values may arise
from runtime errors, missing data, or an intentional value of null.

Because SuperSQL has [_first-class errors_](error.md) (obviating the need to
serialize error conditions as nulls) and [_sum types_](union.md) (obviating
the need to flatten sum types into columns and occupy the absent component
types with nulls), the use of null values is discouraged.

That said, SuperSQL supports the null value for backward compatibility with
their pervasive use in SQL, database systems, programming languages, and serialization
formats.

## No Typed Nulls

Unlike SQL, where a null of a column takes on the column's type, `null` in
SuperSQL is a value of its own type.  There is no null of type `int64` or of
type `string`.  Instead, a value that may be an `int64` or `null` has the
[union](union.md) type `int64|null`, e.g., a nullable column of a SQL table
or a Parquet file.

So a cast of `null` to a type `T` that doesn't admit null yields `null` as a
value of the union `T|null`:
```mdtest-spq
# spq
values cast(null, <ip>)
# input

# expected output
null::(ip|null)
```
and the absence of a value of type `T` is represented not by a typed null
but by the none of the [option](option.md) type `option(T)`, e.g.,
`none::int64`.

## Nulls and Type Checking

The [type checker](../intro.md#type-checking) treats null as SQL does
rather than as a type that must be handled.  A value whose type is a union
with `null` may generally be used where a value of the union's other types
may be used, and an operation on a null value generally yields null, e.g., `x+1`
type checks when `x` has type `int64|null` and is `null` when `x` is null.

This is a deliberate exception to the type checker's handling of
[unions](union.md), [options](option.md), and [missing](none.md#missing)
fields, all of which must be handled explicitly.  Nullable columns are
pervasive in SQL tables and in formats like Parquet and CSV, and requiring
every query over such data to handle every possible null would turn
ordinary SQL queries into type errors.  So with respect to nulls, type
checking is not sound: a query that type checks may still compute nulls
from null inputs, just as it would in SQL.

## Null Comparisons

As in SQL, to test if a value is null, it cannot be compared to another null
value, which by definition, is always false, i.e., two unknown values cannot
be known to be equal.  Instead the [`IS NULL`](../expressions/comparisons.md) operator or
[coalesce](../functions/generics/coalesce.md) function should be used.

## Examples
---
_The null value_

```mdtest-spq
# spq
values typeof(null)
# input

# expected output
<null>
```

---

_Test for null with IS NULL_

```mdtest-spq
# spq
values
  this == null,
  this != null,
  this IS NULL,
  this IS NOT NULL
# input

# expected output
null
null
true
false
```

---

_Error values are not null values_

```mdtest-spq -dynamic
# spq
values {out:y}
# input
{x:1}
{x:2,y:3}
null
# expected output
{out:error("no such field y")}
{out:3}
{out:null}
```

---

_Use coalesce to easily skip over nulls and missing values_

```mdtest-spq
# spq
const DEFAULT = 100
values coalesce(y,x,DEFAULT)
# input
{x:1}
{x:2,y:3}
{x:4,y:null}
null
# expected output
1
3
4
100
```
