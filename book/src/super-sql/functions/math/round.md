# round

round a number

## Synopsis

```
round(val: number) -> number
```

## Description

The `round` function returns its argument `val`, which must be a numeric type,
rounded to the nearest integer value.  The return type retains the type of the argument.

## Examples

---

```mdtest-spq
# spq
values round(this)
# input
3.14
-1.5::float32
0
1
# expected output
3.
-2.::float32
0
1
```

---

_Halfway values round away from zero_

```mdtest-spq
# spq
values {in:this, round:round(this)}
# input
2.5
-2.5
0.5
# expected output
{in:2.5,round:3.}
{in:-2.5,round:-3.}
{in:0.5,round:1.}
```
