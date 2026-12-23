# Types

SuperSQL has a comprehensive types system that adheres to the
[ADM](../../formats/model.md)
comprising
[primitive types](../../formats/model.md#1-primitive-types),
[complex types](../../formats/model.md#2-complex-types),
[sum types](union.md),
[options](option.md),
[super types](super.md),
[named types](named.md),
the [null type](null.md),
the [none and missing types](none.md),
the [any type](#the-any-type),
and first-class
[errors](error.md) and [types](type.md).

The syntax of individual literal values as well as types follows
the [SUP format](../../formats/sup.md) in that any legal
SUP value is also a valid SuperSQL literal.

Likewise, any SUP type is also valid type syntax, which may be used
in [cast](../expressions/cast.md) expressions or
[type declarations](../declarations/types.md).

Note that the type decorators in SUP utilize a double colon (`::`)
syntax that is compatible with [cast](../expressions/cast.md) expressions.

## The Any Type

The type `any` is the top type of the type system: every type conforms to
`any`, so a value of any type may be used where `any` is expected.

No value has the type `any` itself.  Instead, a value cast to `any` becomes a
[super value](super.md) of type `super(all)`, which holds the value along with
its type, where `all` is the type of the value held by `super(all)` and
appears only there.  In SUP, such a value is written `<value>::any`.
Since `null` is a value of `any`, `null` cast to `any` is `null::any`,
not a null of `any|null`.

The type `any` is SuperSQL's answer to the JSON or Variant column of a
relational [frankentype](../../adm.md#the-frankentype): a slot that may hold a
value of any type.  The difference is that a value of type `super(all)` keeps
its own precise type, and the type checker treats a value of type `any` as
possibly having any type, so a query over it is checked like a query over
[dynamically typed](../intro.md#type-checking) data.

The type `any` also arises from [type fusion](../../type-fusion.md), where it
absorbs every type it is merged with other than `missing`, and it is the type
the [type checker](../intro.md#type-checking) gives to data whose type
isn't known.

## Type Categories in the Documentation

Arguments to [functions](../functions/intro.md)
and [operators](../operators/intro.md) are type checked as described in
[Type Checking](../intro.md#type-checking), and certain functions expect
certain specific types or classes of data types.  The following names for
these categories of types are used throughout the documentation:
* `any` - any SuperSQL data type
* `float` - any floating point type
* `int` - any signed or unsigned integer type
* `number` - either `float` or `int`
* `option` - any [option type](option.md)
* `record` - any [record type](record.md)
* `set` - any [set type](set.md)
* `map` - any [map type](map.md)
* `function` - a function reference or lambda expression

Other than `any`, which is an actual type, these categorical names are not
types and may not be used in a SuperSQL query.  They are simply used to
document expected type categories.

>[!NOTE]
> In a future version of SuperSQL, user-defined function and operator declarations
> will include optional type signatures and these names representing type categories
> may be included in the language for that purpose.
