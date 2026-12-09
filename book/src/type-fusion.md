# Type Fusion

[_Type fusion_](https://openproceedings.org/2017/conf/edbt/paper-62.pdf)
is a process by which a set of input types is merged together
to form one output type where all values of the input types are subtypes
of the output type such that any value of an input type is representable in
a _reasonable way_ (e.g., by marking absent fields as missing) as an
equivalent value in the output type.

Type fusion is implemented by the [`fuse`](super-sql/aggregates/fuse.md) and
[`superfuse`](super-sql/aggregates/superfuse.md) aggregate functions.

A fused type determined by a collection of data can in turn be used in a
cast operation over that collection of data to create a new collection of
data comprising the single, fused type.  The process of transforming data
in this fashion is called _data fusion_.

Data fusion is implemented by the [`fuse`](super-sql/operators/fuse.md) and
[`superfuse`](super-sql/operators/superfuse.md) operators.

The simplest fusion function is a
[sum type](https://en.wikipedia.org/wiki/Tagged_union), e.g., `int64` and `string` fuse
into `int64|string`.  More interesting fusion functions apply to record types, e.g.,
these two record types
```
{a:int64}
{b:string}
```
fuse to the type
```
{a:int64|missing,b:string|missing}
```
where a field that is absent from some of the input types is marked
[`missing`](super-sql/types/none.md#missing).

When the output type models a relational schema and the input types are derived
from semi-structured data, then this technique resembles
_schema inference_ in other systems.

>[!NOTE]
> Schema inference also involves the inference of particular primitive data types from
> string data when the strings represent dates, times, IP addresses, etc.
> The [infer](super-sql/operators/infer.md) operator performs this function and can be easily applied to the
> output of type fusion.

A fused type computed over heterogeneous data represents a typical
design pattern of a data warehouse, where a relational table
with a single very-wide type-fused schema defines slots for all possible
input values and the columns are sparsely populated by each row value
with missing columns set to null.

While super-structured data natively represents heterogeneous data and
fortunately does not require a fused schema to persist data, type fusion
is nonetheless very useful:
* for _static type checking_, where the fused type of a query's input is
the type that the query is checked against;
* for _columnar storage_, where values of many types are stored as values
of one fused type;
* for _data exploration_, when sampling or filtering data to look at
slices of raw data that are fused together;
* for _exporting ADM data_ to other systems and formats,
where formats like Parquet or a tabular structure like CSV require fixed schemas; and,
* for _ETL_, where data might be gathered from APIs using SuperDB,
transformed in a SuperDB pipeline, and written to another data warehouse.

## Fused Types and Super Types

Type fusion comes in two forms, which compute the same fused type but
differ in whether a fused value remembers the type it had before it was fused.

### Plain Fusion

The [`fuse`](super-sql/aggregates/fuse.md) aggregate function computes a plain
fused type, built only from the ordinary types of the
[ADM](formats/model.md):
```mdtest-spq
# spq
aggregate fuse(this)
# input
{a:1}
{b:"x"}
# expected output
<{a:int64|missing,b:string|missing}>
```
The [`fuse`](super-sql/operators/fuse.md) operator
[upcasts](super-sql/functions/types/upcast.md) each input value to this type.
A field absent from a value is filled in with `missing`, and a value of a
field whose type varies becomes a value of a union:
```mdtest-spq
# spq
fuse
# input
{a:1}
{b:"x"}
# expected output
{a:1::(int64|missing),b:missing::(string|missing)}
{a:missing::(int64|missing),b:"x"::(string|missing)}
```
Every output value now has exactly the fused type, which is what a
fixed-schema format like Parquet or CSV needs.

But plain fusion is _lossy_.  A fused value has the fused type and nothing
records the type it started with.  The
[`defuse`](super-sql/functions/types/defuse.md) function undoes what it can by
removing unions and missing fields, and for many values that is enough.
But in general the original can't be recovered, because fusion discards
* whether a value was a value of a union type before it was fused,
* the order of a record's fields when it differs from the order of the fused type,
* the element type of an empty array, set, or map, and
* the original symbols of an enum type that was merged with another.

For example, the first value here is a union value going in and a plain
`int64` coming out:
```mdtest-spq
# spq
fuse | defuse(this)
# input
{a:1::(int64|string)}
{a:"foo"}
# expected output
{a:1}
{a:"foo"}
```

### Super Fusion

The [`superfuse`](super-sql/aggregates/superfuse.md) aggregate function computes the
same fused type but wraps a [super type](super-sql/types/super.md) around each part
of it where the input types differ:
```mdtest-spq
# spq
aggregate superfuse(this)
# input
{a:1}
{b:"x"}
# expected output
<{a:super(int64|missing),b:super(string|missing)}>
```
A value of a super type, called a _super value_, is a value encoded in the
fused type together with its _subtype_, which is the type the value had
before it was fused.  The [`superfuse`](super-sql/operators/superfuse.md) operator
upcasts each input value to the superfused type, recording a subtype
wherever a super type appears:
```mdtest-spq -superfused {data-layout="stacked"}
# spq
superfuse
# input
{a:1}
{b:"x"}
# expected output
{a:super(1::(int64|missing),<int64>),b:super(missing::(string|missing),<missing>)}
{a:super(missing::(int64|missing),<missing>),b:super("x"::(string|missing),<string>)}
```
The first record's `a` is the value `1` encoded in the fused type
`int64|missing` with subtype `int64`, and its `b` is `missing` with subtype
`missing`, i.e., the field wasn't there.

Because every super value carries its subtype, super fusion is
_invertible_.  The [`superdefuse`](super-sql/functions/types/superdefuse.md) function
converts each super value back to its subtype and recovers exactly the
value that went in, including the union that plain fusion lost above:
```mdtest-spq
# spq
superfuse | superdefuse(this)
# input
{a:1::(int64|string)}
{a:"foo"}
# expected output
{a:1::(int64|string)}
{a:"foo"}
```

A super value behaves like the value it represents, so
[`typeof`](super-sql/functions/types/typeof.md) returns its subtype, and super values
in query results are displayed as their original values unless the
`-superfused` option of [super](command/super.md) is given.  The
`superfuse` example above shows super values only because it turns that
option on.  Normally, superfused data looks the same coming out as it did
going in.  See [super types](super-sql/types/super.md) for details.

### Choosing Between Them

| | Plain fusion | Super fusion |
|---|---|---|
| Aggregate function | [`fuse`](super-sql/aggregates/fuse.md) | [`superfuse`](super-sql/aggregates/superfuse.md) |
| Operator | [`fuse`](super-sql/operators/fuse.md) | [`superfuse`](super-sql/operators/superfuse.md) |
| Fused type | ordinary types only | super types where input types differ |
| A fused value | has the fused type | has the fused type and remembers its subtype |
| Inverse | [`defuse`](super-sql/functions/types/defuse.md), approximate | [`superdefuse`](super-sql/functions/types/superdefuse.md), exact |

Use plain fusion when data is leaving the ADM, e.g., to write
Parquet or CSV or to load a relational table in another system, or when you
simply want to see the shape of some data.  Such formats can't represent
a super type, so the original data must be altered to fit their rigid
structure and can't always be restored.

Use super fusion when the data is staying in SuperDB and each value must
keep its own type.  This is the form SuperDB itself relies on:
[BSUP](formats/bsup.md) column frames store values of many types as
super values of one fused type, which gives heterogeneous data the
performance of a columnar format without losing the type of any value.

## Fused Types and Optional Fields

A field that is absent from some of the values has a fused type that includes
`missing`, e.g., `int64|missing`, and each fused value holds `missing` for a
field it doesn't have.  The type `missing` describes how data was fused and
isn't meant to be computed with, so a query must handle such a field, e.g., with
`?.` or [ok](super-sql/functions/generics/ok.md) (see [missing](super-sql/types/none.md#missing)).

When fused data is to be kept as a schema, e.g., to define a
[table](super-sql/statements/create-table.md) or to write Parquet, a field that may be
absent is better expressed as an
[optional field](super-sql/types/option.md#optional-fields), whose type
`option(T)` says that the field may be absent without the `missing` type.
The [optionize](super-sql/functions/types/optionize.md) function converts a fused
type to this form by replacing each `missing|T` with `option(T)`, and a
[cast](super-sql/expressions/cast.md) to the result turns each absent field into the
none of its option type, e.g., given the fused type
`{a:int64,b:string|missing}` of these records:
```mdtest-spq
# spq
values cast(this, optionize(<{a:int64,b:string|missing}>))
# input
{a:1}
{a:2,b:"x"}
# expected output
{a:1,b?:none::string}
{a:2,b?:"x"}
```

Conversely, an optional field in the input to fusion is an option type like
any other, so optional fields of the same name are merged by merging their
types and an optional field merged with a plain field of the same name is
the sum of the two types.

## The Mechanism

The foundation of type fusion is to merge record types by their field names
while other types are generally merged with sum types.

For example, type `{a:int64}` merged with type `{b:string}`
is type `{a:int64|missing,b:string|missing}`.

When fields overlap, `{a:int64,c:bool}` merged with type `{b:string,c:bool}`
is type `{a:int64|missing,b:string|missing,c:bool}`, since every value has
a field `c`.

And when fields overlap _and_ their types conflict,
then a sum type is used to represent the overlapping types,
e.g., the types
```
{a:int64,c:bool}
{b:string,c:string}
```
are fused as
```
{a:int64|missing,b:string|missing,c:bool|string}
```

Arrays, maps, and sets are merged by merging their constituent types, e.g.,
the element type of the array or set and the key/value types of a map.

For example, the types
```
{a:[int64],b:set[string]}
{a:[string]}
```
are fused as
```
{a:[int64|string],b:set[string]|missing}
```

## Detailed Algorithm

Type fusion may be formally defined as a function over types:
```
T = F(T1, T2, ... Tn)
```
where `T` is the fused type and `T1...Tn` are the input types.

When `F()` can be decomposed into an iterative application
of a merge function `m(type, type) -> type`
```
F(T1, T2, ... Tn) = m(m(m(T1, T2), T3), ... Tn)
```
then type fusion may be computed iteratively over a set of arbitrary types.

And when `m()` is commutative and associative, then the fused type can be computed
in parallel without respect to the input order of the data.

The merge function `m(t1,t2)` implemented by SuperSQL combines complex types
by merging their structure and combines otherwise incompatible types
with a union type as follows.

When `t1` and `t2` are the same type, the merged type is that type.

When either type is a super type, its fused type is merged in its place.

When `t1` and `t2` are different categories of types (e.g., record and array,
a set and a primitive type, two different primitive types, and so forth), then
the merged type is simply their sum type `t1|t2`.

When one type (e.g., `t1`) is a union type and the other (e.g., `t2`) is not,
then `t2` is added to the members of `t1` if not already a member of
the union, except that when `t2` is a complex type and `t1` already has a
member of the same category that isn't a named type, `t2` is merged
recursively with that member.  A fused union thus has at most one record
type, one array type, and so forth, apart from its named types.

When `t1` and `t2` are the same category of type, then they are merged as follows:
* for record types, the fields of `t1` and `t2` are matched by name and for
each matched field present in both types, the merged field is the recursive
merge of the two field types, and each field present in only one of the
types is included with the merge of its type and `missing`,
* for array types, the result is an array type whose element type is the recursive
merge of the two element types,
* for set types, the result is a set type whose element type is the recursive
merge of the two element types,
* for map types, the result is a map type whose key type is the recursive
merge of the two key types and whose value type is the recursive merge of the two
value types,
* for union types, the result is a union type comprising all the member types of
`t1` and `t2`, combined as described above for adding a type to a union,
* for error types, the result is an error type comprising the recursive merge of
the two contained types,
* for option types, the result is an option type comprising the recursive merge of
the two contained types,
* for enum types, the result is an enum type comprising the symbols of `t1`
followed by any symbols of `t2` that are not in `t1`, and
* for named types, which are never merged with one another or with their
underlying types, the result is the sum type of the two types `t1|t2`.

The element type `none` of an empty array, set, or map is absorbed by the
element type it is merged with, e.g., `[none]` merged with `[int64]` is
`[int64]`.

The type `any` absorbs every type it is merged with other than `missing`,
so merging `any` with a type that may be missing is `any|missing`.

The fields of a fused record type are ordered by combining the field orders
of all of the input record types, which preserves the order of the input
types where they agree.  The fused type therefore depends only on the set
of input types and not on the order in which they are merged.

### Super Types

The superfused type is computed from the fused type `T` by comparing each
input type `Ti` with `T` and placing a super type at each point where they
differ:
* a field of a record type is wrapped where its type in `Ti` differs from its
type in `T`, including a field of `T` that is absent from `Ti`, whose
subtype is `missing`,
* a record type itself is wrapped only when the order of the fields of `Ti`
differs from the order of the fields of `T`,
* an array, set, map, union, enum, error, or option type is wrapped when it
differs from the corresponding type in `Ti`, with its contained types
treated recursively,
* a part of `T` that is `any` becomes `super(all)`, which holds a value of
any type along with its type, and
* a part of `T` that is the same in every input type, or that is a named
type, is not wrapped.

Thus, the super types of a superfused type mark exactly the places where
values of different types were combined, and each such place in a
superfused value records the subtype needed to invert the fusion.

For further information and examples of type fusion, see the documentation for the
[`fuse`](super-sql/aggregates/fuse.md) and [`superfuse`](super-sql/aggregates/superfuse.md)
aggregate functions and the [`fuse`](super-sql/operators/fuse.md) and
[`superfuse`](super-sql/operators/superfuse.md) pipe operators.
