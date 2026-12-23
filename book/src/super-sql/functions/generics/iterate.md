# iterate

apply a function to its own result until it converges

## Synopsis

```
iterate(x: any, f: function, max: int64) -> any|error
iterate(x: any, f: function, max: int64, done: function) -> any|error
```

## Description

>[!NOTE]
> `iterate` is experimental.  Its name, arguments and behavior may change.

The `iterate` function applies a single-argument function `f` to `x`,
then to the result, and so on, and returns the first result that `f`
returns unchanged: a fixed point of `f`.  A result is unchanged when it has
the same type and value as the argument it came from.

With a fourth argument `done`, a single-argument function that returns a
Boolean, `iterate` stops instead at the first value for which `done` is true,
testing `x` before the first round and each result after it.

`f` and `done` take the same forms as the function argument of
[`map`](map.md): a [declared function](../../declarations/functions.md) or a
built-in function written `&<name>`, or a lambda expression.  `f` must return
values of the type of its argument, and `done` must return a `bool`.

`max` is a constant integer from 1 to 1000000: the most times `f` is
applied.  A value that hasn't converged after `max` rounds gives an error
whose `on` field is its last value:
```
error({message:"iterate: not converged after <max> rounds",on:<value>})
```

An error or a null, in `x` or returned by `f`, stops the iteration for that
value and is the result.  An error returned by `done` is the result too.

Each row is iterated on its own, so rows that converge early stop early
while the others go on.

## Examples

---

_Halve a number until it reaches 1_

```mdtest-spq
# spq
fn half(x): x > 1 ? x / 2 : x
values iterate(this, &half, 100)
# input
1
8
1000000
# expected output
1
1
1
```

---

_A value that doesn't converge in time is an error with its last value_

```mdtest-spq
# spq
fn half(x): x > 1 ? x / 2 : x
values iterate(this, &half, 3)
# input
2
8
# expected output
1
error({message:"iterate: not converged after 3 rounds",on:1})
```

---

_Newton's method for a square root, stopped by a tolerance_

```mdtest-spq
# spq
fn newton(s): {a:s.a, x:(s.x + s.a / s.x) / 2.}
fn close(s): abs(s.x * s.x - s.a) < 1e-9
values iterate({a:this, x:this}, &newton, 100, &close).x
# input
9.
2.
# expected output
3.
1.4142135623746899
```

---

_Grow a set until it is closed under a function, with a lambda_

```mdtest-spq
# spq
values iterate(this, lambda s: set[...s, ...map(s, lambda x: (x * 2) % 7)], 10)
# input
set[1]
set[3]
# expected output
set[1,2,4]
set[3,5,6]
```
