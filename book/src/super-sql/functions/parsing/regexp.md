# regexp

perform a regular expression search on a string

## Synopsis

```
regexp(re: string, s: string) -> [string]
```

## Description

The `regexp` function returns an array of strings holding the text
of the leftmost match of the regular expression `re`, which is
a [regular expression](../../queries.md#regular-expression),
and the matches of each parenthesized subexpression (also known as capturing
groups) if there are any. An empty array indicates no match.

## Examples

---

_Regexp returns an array of the match and its subexpressions_

```mdtest-spq
# spq
values regexp(r'foo(.?) (\w+) fr.*', this)
# input
"seafood fool friend"
# expected output
["food fool friend","d","fool"]
```

---

_An empty array is returned if there is no match_

```mdtest-spq
# spq
values regexp("bar", this)
# input
"foo"
# expected output
[]::[string]
```
