# Functions

An invocation of a built-in function may appear in any
[expression](../expressions/intro.md).
A function takes zero or more positional arguments and always produces
a single output value.  There are no named function parameters.

A [declared function](../declarations/functions.md) whose name conflicts with a
built-in function name overrides the built-in function.

Functions are generally polymorphic and can be called with values of varying type
as their arguments.  When type errors occur, functions will return structured errors
reflecting the error.

A function may also be called with [method syntax](../expressions/functions.md#method-syntax),
where its first argument precedes the function name, e.g., `x.ok()` is `ok(x)`.

>[!NOTE]
> The arguments of a function call are statically type checked, but the types of most
> function results are not yet inferred and are treated as unknown.
> Type signatures for functions will be supported in a future version.

Throughout the function documentation, expected parameter types and the return type
are indicated with type signatures having the form
```
<name> ( [ <formal> : <type> ] [ , <formal> : <type> ] ) -> <type>
```
where `<name>` is the function name, `<formal>` is an identifier representing
the formal name of a function parameter,
and `<type>` is either the name of an actual [type](../types/intro.md)
or a documentary pseudo-type indicating categories defined as follows:
* _any_ - any SuperSQL data type
* _float_ - any [floating point](../types/numbers.md#floating-point) type
* _int_ - any [signed](../types/numbers.md#signed-integers) or
    [unsigned](../types/numbers.md#unsigned-integers) integer type
* _number_ - any [numeric](../types/numbers.md) type
* _option_ - any [option type](../types/option.md)
* _record_ - any [record type](../types/record.md)
