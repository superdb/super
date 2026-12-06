# greatest

largest of its arguments

## Synopsis

```
greatest(val: number [, ... val: number]) -> number
greatest(val: timestamp [, ... val: timestamp]) -> timestamp
greatest(val: duration [, ... val: duration]) -> duration
```

## Description

The `greatest` function returns the largest of its arguments, which must be
[numbers](../../types/numbers.md), [timestamps](../../types/time.md), or
[durations](../../types/time.md).
If any argument is `null`, the result is `null`, even if another argument
has some other type.
Otherwise, an argument of any other type, including `none` and `missing`,
results in an error.

If all the arguments have the same type, the result has that type.
Otherwise, the result is a `float64` if any argument is a float, an `int64`
if any is a signed integer, or a `uint64` if they're all unsigned integers.

## Examples

---

_The largest of the fields in each record_

```mdtest-spq
# spq
values {...this, greatest:greatest(a,b,c)}
# input
{a:1,b:5,c:3}
{a:-1.5,b:-2.5,c:-0.5}
{a:1,b:null,c:3}
# expected output
{a:1,b:5,c:3,greatest:5}
{a:-1.5,b:-2.5,c:-0.5,greatest:-0.5}
{a:1,b:null,c:3,greatest:null}
```

---

_The most recent of two timestamps_

```mdtest-spq
# spq
values {...this, last_login:greatest(web_login,app_login)}
# input
{web_login:2025-03-01T10:00:00Z,app_login:2025-02-20T18:45:00Z}
{web_login:2025-01-05T09:15:00Z,app_login:2025-03-02T07:30:00Z}
# expected output
{web_login:2025-03-01T10:00:00Z,app_login:2025-02-20T18:45:00Z,last_login:2025-03-01T10:00:00Z}
{web_login:2025-01-05T09:15:00Z,app_login:2025-03-02T07:30:00Z,last_login:2025-03-02T07:30:00Z}
```

---

_The result type for mixed and matching argument types_

```mdtest-spq
# spq
values {...this, greatest:greatest(a,b)}
# input
{a:3,b:2.5}
{a:1::uint8,b:-1}
{a:2::int8,b:3::int8}
# expected output
{a:3,b:2.5,greatest:3.}
{a:1::uint8,b:-1,greatest:1}
{a:2::int8,b:3::int8,greatest:3::int8}
```

---

_An argument of an unsupported type_

```mdtest-spq
# spq
values greatest("a", 1)
# input
null
# expected output
error({message:"greatest: not a number",on:"a"})
```
