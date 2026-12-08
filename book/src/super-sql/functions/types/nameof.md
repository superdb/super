# nameof

the name of a named type

## Synopsis

```
nameof(val: any) -> string
```

## Description

The `nameof` function returns the type name of `val` as a string if `val` is a
value of a named type or is a type value of a named type.
Otherwise, it returns an error.

## Examples

---

_A value of a named type yields its name and a value of an unnamed type yields an error_

```mdtest-spq
# spq
values nameof(this)
# input
type port=int16
80::port
80
# expected output
"port"
error({message:"nameof: not a value of a named type",on:80})
```

---

_A named type value yields its name and an unnamed type value yields an error_

```mdtest-spq
# spq
values nameof(this)
# input
type port=int16
<port>
<int16>
# expected output
"port"
error({message:"nameof: not a named type",on:<int16>})
```
