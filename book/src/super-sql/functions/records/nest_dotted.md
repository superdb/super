# nest_dotted

transform fields in a record with dotted names to nested records

## Synopsis

```
nest_dotted(val: record) -> record
```

## Description

The `nest_dotted` function returns a copy of `val` with all of its top-level
dotted field names converted into nested records.  Dotted names inside nested
records are not converted.

Fields whose names share a prefix are gathered into one nested record at the
position of the first of them, so other fields may change order.
It is an error if one field's dotted path is the same as, or the start of,
another field's path (for example, `a` and `a.b`, or `a.b` and `a.b.c`).

## Examples

---

```mdtest-spq
# spq
values nest_dotted(this)
# input
{"a.b.c":"foo"}
# expected output
{a:{b:{c:"foo"}}}
```

---

_Fields that share a prefix are nested in the same record_

```mdtest-spq
# spq
values nest_dotted(this)
# input
{"a.b":1,"a.c":2}
# expected output
{a:{b:1,c:2}}
```

---

_Only top-level dotted names are converted_

```mdtest-spq
# spq
values nest_dotted(this)
# input
{"a.b":{"c.d":1}}
# expected output
{a:{b:{"c.d":1}}}
```

---

_A dotted name that collides with another field is an error_

```mdtest-spq
# spq
values nest_dotted(this)
# input
{"a":1,"a.b":2}
# expected output
error({message:"nest_dotted: duplicate field: \"a\"",on:{a:1,"a.b":2}})
```
