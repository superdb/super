# position

find position of a substring

## Synopsis

```
position(s: string, sub: string) -> int64
position(sub: string IN s:string) -> int64
```

## Description

The `position` function returns the 1-based index where string `sub` first
occurs in string `s`, counting Unicode code points as
[slices](../../expressions/slices.md) and [substring](substring.md) do.
If `sub` is not a sub-string of `s` then 0 is returned.
The index is always 1-based, whatever the
[index_base](../../declarations/pragmas.md) pragma is set to.
Check for 0 before using the result in a slice or in `substring`.  With the
default 0-based `index_base`, subtract 1 from the result; without the check,
a not-found result becomes -1, and a slice or `substring` that starts at -1
begins at the last character.  With `index_base` set to 1, use the result as
is; without the check, a not-found result of 0 begins a slice or `substring`
at the first character.

The second form in the synopsis is SQL syntax, and it works in pipe queries
too.

## Examples

---

```mdtest-spq
# spq
values position(s, sub)
# input
{s:"foobar",sub:"bar"}
# expected output
4
```

---

_0 means the substring wasn't found_

```mdtest-spq
# spq
values {input:this, pos:position(this, "bar")}
# input
"foobar"
"foo"
# expected output
{input:"foobar",pos:4}
{input:"foo",pos:0}
```

---

_The SQL syntax_

```mdtest-spq
# spq
SELECT position('bar' IN s) AS pos
# input
{s:"foobar"}
# expected output
{pos:4}
```

---

_Code points are counted, so subtracting 1 (after checking for 0) gives a 0-based index for a slice_

```mdtest-spq
# spq
values {input:this, pos:position(this, "bar")}
| values {input, pos, rest:pos > 0 ? input[pos-1:] : null}
# input
"éébar"
"foo"
# expected output
{input:"éébar",pos:3,rest:"bar"}
{input:"foo",pos:0,rest:null}
```
