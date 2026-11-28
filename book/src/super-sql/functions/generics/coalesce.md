# coalesce

return first value that is not null, an error, none, or missing

## Synopsis

```
coalesce(val: any [, ... val: any]) -> any
```

## Description

The `coalesce` function returns the first of its arguments that is not null,
an error, `none`, or `missing`.  It returns null if all its arguments are
null, an error, `none`, or `missing`.

## Examples

---

```mdtest-spq
# spq
values coalesce(null, error("missing"), error({x:"foo"}), this)
# input
1
# expected output
1
```

---

```mdtest-spq
# spq
values coalesce(null, error({x:"foo"}), this)
# input
error("bar")
# expected output
null
```

---

```mdtest-spq
# spq
values {input:this, first:coalesce(this?.a, this?.b)}
# input
{a:1}
{b:2}
{c:3}
# expected output
{input:{a:1},first:1}
{input:{b:2},first:2}
{input:{c:3},first:null}
```
