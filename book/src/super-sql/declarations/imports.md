# Imports

An import declaration makes the declarations of a package available to a query
as a module.  Imports are declared with the syntax
```
import <name>[@<version>] [as <alias>]
```
or
```
import "<path>" [as <alias>]
```
The first form imports `<name>`, a package installed with
[`super get`](../../command/get.md).  The second form imports the package in
the directory `<path>`, which needn't be installed.

The module is bound to `<alias>` or, if there's no alias, the package's name.
The alias may not be `this`.
Like other declarations, imports must appear in the declaration section of a
[scope](../queries.md#scope).

## Members

A query refers to a declaration in a module, called a member, as
`<alias>.<name>`.  Members of each kind are used as follows:

| Member | Use |
|--------|-----|
| [constant](constants.md) | `geo.R` |
| [type](types.md) | `<geo.Point>`, `p::geo.Point` |
| [query](queries.md) | `geo.cities` (as an operator or a subquery) |
| [function](functions.md) | `geo.dist(p, q)`, or `&geo.dist` as a function value |
| [operator](operators.md) | `geo.scale 2`, `call geo.scale 2`, or `geo.origin` with no arguments |

A module itself isn't a value.  Where an alias like `geo` is bound, use
`this.geo` to refer to a field named `geo`, e.g., `this.geo.R` is field
`R` of field `geo`.  In a SQL query, a table named `geo` hides the module,
so `geo.R` is column `R` of the table.

A module's declarations see each other and the modules they import but not
the declarations of the query that imports them.  All of a package's
scripts form one scope, so a declaration in one script may refer to
a declaration in another.

A type declared in a module is named in query results by the package's name,
a dot, and the type's name, e.g., a type `Point` declared in package `geo`
is named `geo.Point` even if `geo` is imported with an alias.

## Versions

A version in an import, like `geo@1` or `geo@1.2`, selects installed versions
whose leading parts match it, e.g., `geo@1` matches any `1.x.x` version.
An import without a version matches any version.

A query uses one version of each package: the highest installed version that
matches every import of the package, including the imports in other packages.
If no installed version matches them all, the query is an error.

## Paths

The path of an import is relative to the directory of the file that contains
the import or, for query text that isn't in a file (e.g., given with `-c`),
the current directory.  A package imported by path is used as it is, so a
change to it takes effect without reinstalling it.

A path import in an installed package must refer to a directory within the
package.

## Availability

Imports are available in queries run by [`super`](../../command/super.md),
[`super compile`](../../command/compile.md), and
[`super db`](../../command/db.md).  When `super db` runs a query on a remote
database, it sends the query's packages with the query, so the packages
needn't be installed where the database runs.

Queries sent to the database service's API directly, including those of its
MCP tools, can't import packages unless the request carries them.

A package can't declare a type computed by a query, like
`type T = (from f | values typeof(this))`, since the query would read data
whenever the package is imported.

## Examples

---

_A package_

Given a package in the directory `geo` with the manifest `geo/package.sup`
```
{name:"geo",version:"1.0.0"}
```
and the script `geo/src/geo.spq`
```
const R = 6371
type Point = {x:float64,y:float64}
fn dist(p, q): sqrt((p.x-q.x)*(p.x-q.x) + (p.y-q.y)*(p.y-q.y))
op scale k: (
  values {x:x*k, y:y*k}::Point
)
```
install it with
```
super get ./geo
```
and import it in a query:
```
super -s -c '
  import geo
  values geo.R, geo.dist({x:0.,y:0.}, {x:3.,y:4.})
'
```
```
6371
5.
```

---

_An operator of a module imported with an alias_
```
echo '{x:1.,y:2.}' | super -s -c '
  import geo as g
  g.scale 3
' -
```
```
type "geo.Point"={x:float64,y:float64}
{x:3.,y:6.}::geo.Point
```

---

_A package imported by its path_
```
super -s -c 'import "./geo" values geo.R'
```
```
6371
```
