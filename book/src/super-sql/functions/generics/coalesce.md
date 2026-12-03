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

>[!NOTE]
>See the `??` operator in [None and Missing](../../types/none.md#none) for a
>pipe-query alternative that gives `none` instead of `null` when the values
>are absent, as in the last example below.  Unlike `coalesce`, `??` doesn't
>skip errors, but [ok](ok.md) can turn them into `none` first.  The `null`
>return follows the SQL standard.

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
values {input:this, function:coalesce(this?.a, this?.b), operator:this?.a ?? this?.b}
# input
{a:1}
{b:2}
{c:3}
{a:error("bad"),b:4}
# expected output
{input:{a:1},function:1,operator:1}
{input:{b:2},function:2,operator:2}
{input:{c:3},function:null}
{input:{a:error("bad"),b:4},function:4,operator:error("bad")}
```
