# uuid

generate a new UUID

## Synopsis

```
uuid() -> uuid
```

## Description

The `uuid` function takes no arguments and returns a new version 7
[UUID](https://www.rfc-editor.org/rfc/rfc9562) as a value of type
[`uuid`](../../../formats/model.md#1-primitive-types).  Each call returns
a different value, so each input value gets its own UUID, e.g., to serve as
a unique ID for a record.

A version 7 UUID begins with a millisecond timestamp of when it was
generated, followed by random bits, so sorting UUIDs from `uuid` puts them
roughly in the order they were created.

In [SUP](../../../formats/sup.md), a `uuid` value is written without quotes
as 32 hexadecimal digits in five groups separated by hyphens, e.g.,
`f81d4fae-7dec-11d0-a765-00a0c91e6bf6`.
A [cast](../../expressions/cast.md) converts a `uuid` to a `string` in that
form or to its 16 bytes, and converts either back to a `uuid`.  A string
cast to `uuid` may use uppercase hexadecimal digits.  It may also leave out
the hyphens, or keep them and be enclosed in braces or begin with
`urn:uuid:`, which must be lowercase.

## Examples

---

_Running this command_
```
super -s -c 'values {name:"alice"},{name:"bob"} | put id:=uuid()'
```
_produces values like these, which differ each time it runs_
```
{name:"alice",id:01a2538f-d1e0-7ab4-b9c4-27041eb86b02}
{name:"bob",id:01a2538f-d1e0-7c4d-9ba9-e50c9e0859ef}
```

---

_Every call returns a different UUID_

```mdtest-spq
# spq
values {name:this, id:uuid()}
| aggregate names:=count(), ids:=count(distinct id)
# input
"alice"
"bob"
"carol"
# expected output
{names:3,ids:3}
```

---

_Cast strings to `uuid`_

```mdtest-spq
# spq
values {in:this, out:this::uuid}
# input
"f81d4fae-7dec-11d0-a765-00a0c91e6bf6"
"{F81D4FAE-7DEC-11D0-A765-00A0C91E6BF6}"
"f81d4fae7dec11d0a76500a0c91e6bf6"
"urn:uuid:f81d4fae-7dec-11d0-a765-00a0c91e6bf6"
"not a uuid"
# expected output
{in:"f81d4fae-7dec-11d0-a765-00a0c91e6bf6",out:f81d4fae-7dec-11d0-a765-00a0c91e6bf6}
{in:"{F81D4FAE-7DEC-11D0-A765-00A0C91E6BF6}",out:f81d4fae-7dec-11d0-a765-00a0c91e6bf6}
{in:"f81d4fae7dec11d0a76500a0c91e6bf6",out:f81d4fae-7dec-11d0-a765-00a0c91e6bf6}
{in:"urn:uuid:f81d4fae-7dec-11d0-a765-00a0c91e6bf6",out:f81d4fae-7dec-11d0-a765-00a0c91e6bf6}
{in:"not a uuid",out:error({message:"cannot cast to uuid",on:"not a uuid"})}
```

---

_Cast a `uuid` to a string or to its 16 bytes_

```mdtest-spq
# spq
values {in:this, str:this::string, bytes:this::bytes}
# input
f81d4fae-7dec-11d0-a765-00a0c91e6bf6
# expected output
{in:f81d4fae-7dec-11d0-a765-00a0c91e6bf6,str:"f81d4fae-7dec-11d0-a765-00a0c91e6bf6",bytes:0xf81d4fae7dec11d0a76500a0c91e6bf6}
```
