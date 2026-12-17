# drop

[✅](../intro.md#data-order)&ensp; drop fields from record values

## Synopsis

```
drop <field> [, <field> ...]
```
## Description

The `drop` operator removes one or more fields from records in the input sequence
and copies the modified records to its output.  If a field to be dropped
is not present, then no effect for the field occurs.  A nested record whose
fields are all dropped is itself dropped, though a top-level record becomes an
empty record.

The keys of a [map](../types/map.md) with string keys are dropped like
fields, e.g., `drop b` on `map{"a":1,"b":2}` is `map{"a":1}`, though a map
whose keys are all dropped remains an empty map.  Other non-record values
are copied unmodified.

When any type in a [union](../types/union.md) can have the field, each of the
union's values is replaced by its
[underlying value](../types/union.md#union-value-semantics), even one that
doesn't have the field, and the field is dropped from that.  If the underlying
value is `missing` or `none`, there's nothing left to keep, so the field whose
value is the union is removed entirely, e.g., `drop c.p` on
`{id:1,c:none::({p:int64}|none)}` is `{id:1}`.

## Examples

---

_Drop a field_
```mdtest-spq
# spq
drop b
# input
{a:1,b:2,c:3}
# expected output
{a:1,c:3}
```

---

_Non-record values are copied to output_
```mdtest-spq
# spq
drop a,b
# input
1
{a:1,b:2,c:3}
# expected output
1
{c:3}
```

---

_Drop a field from the values of a union_
```mdtest-spq {data-layout="stacked"}
# spq
drop shape.color
# input
{shape:{radius:1,color:"red"}::({radius:int64,color:string}|{side:int64})}
{shape:{side:2}::({radius:int64,color:string}|{side:int64})}
# expected output
{shape:{radius:1}}
{shape:{side:2}}
```
