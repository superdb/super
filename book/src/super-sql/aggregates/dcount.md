# dcount

count distinct input values

## Synopsis

```
dcount(any) -> int64
```

## Description

The _dcount_ aggregate function uses hyperloglog to estimate distinct values
of the input in a memory efficient manner.  Values are distinct as
[grouping keys](../operators/aggregate.md#description) are, e.g., an option is
the same value as a value equal to its payload.  A null or a
[none](../types/none.md) isn't counted.

## Examples

Count of values in a simple sequence:
```mdtest-spq
# spq
dcount(this)
# input
1
2
2
3
# expected output
3
```

Mixed types are handled:
```mdtest-spq
# spq
dcount(this)
# input
1
"foo"
10.0.0.1
# expected output
3
```

The estimated result may become less accurate with more unique input values:
```mdtest-command
seq 10000 | super -s -c 'dcount(this)' -
```
=>
```mdtest-output
10004
```

Count of values in buckets grouped by key:
```mdtest-spq
# spq
dcount(a) by k | sort
# input
{a:1,k:1}
{a:2,k:1}
{a:3,k:2}
# expected output
{k:1,dcount:2}
{k:2,dcount:1}
```
