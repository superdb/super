# switch

[🎲](../intro.md#data-order)&ensp; route values based on cases

## Synopsis

```
switch <expr>
  case <const> ( <branch> )
  case <const> ( <branch> )
  ...
  [ default ( <branch> ) ]

switch
  case <bool-expr> ( <branch> )
  case <bool-expr> ( <branch> )
  ...
  [ default ( <branch> ) ]
```

## Description

The `switch` operator routes input values to parallel pipe branches
based on case matching.

In this first form, the expression `<expr>` is evaluated for each input value
and its result is
compared with the case values, which must be compile-time constant
expressions.  The value is propagated to the branch of the first case
whose value it equals, as [`==`](../expressions/comparisons.md) compares them.
For example, `1::uint8` and `1.0` both match `case 1`, and an option and
a case that isn't an option match when the option's payload matches the case,
and vice versa.
A value whose type can't be compared with a case's doesn't match it
(e.g., `"1"` doesn't match `case 1`), and an error matches no case
(a case's value can't be an error).
A `null` matches a `null` case, even though `null == null` is `null`, and
a `none` matches only a `none` case (e.g., `case none` or `case none::int64`).

In the second form, each case is evaluated for each input value
in the order that the cases appear.
The first case to match causes the input value to propagate to the corresponding branch.
Even if later cases match, only the first branch receives the value.

In either form, if no case matches, but a default is present,
then the value is routed to the default branch.  Otherwise, the value is dropped.

Only one default case is allowed and it may appear anywhere in the list of cases;
where it appears does not influence the result.

The output of a switch consists of multiple branches that must be merged.
If the downstream operator expects a single input, then the output branches are
combined without preserving order.  Order may be reestablished by applying a
[`sort`](sort.md) at the merge point.

## Examples

---

_Split input into evens and odds_
```mdtest-spq
# spq
switch
  case this%2==0 ( {even:this} )
  case this%2==1 ( {odd:this} )
| sort odd,even
# input
1
2
3
4
# expected output
{odd:1}
{odd:3}
{even:2}
{even:4}
```

---

_Switch on `this` with a constant case_
```mdtest-spq
# spq
switch this
  case 1 ( values "1!" )
  default ( values this::string )
| sort
# input
1
2
3
4
# expected output
"1!"
"2"
"3"
"4"
```

---

_Values match the first case they equal_
```mdtest-spq
# spq
switch this
  case 1 ( values {input:this,case:"1"} )
  case null ( values {input:this,case:"null"} )
  default ( values {input:this,case:"default"} )
| sort case, input
# input
1
1::uint8
1.0
"1"
null
0
# expected output
{input:1,case:"1"}
{input:1::uint8,case:"1"}
{input:1.,case:"1"}
{input:0,case:"default"}
{input:"1",case:"default"}
{input:null,case:"null"}
```
