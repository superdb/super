# Imports

An import declaration makes the declarations of a package available to a
query.  Imports are declared with the syntax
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

The query refers to the package as `<alias>` or, if there's no alias, as `<name>`
for the first form and as the last element of the package's name in its manifest
for the second, e.g., `geo` for a package named `acme.com/geo`.
The alias may not be `this`.
Like other declarations, imports must appear in the declaration section of a
[scope](../queries.md#scope).

## Members

A query refers to a declaration in a package, called a member, as
`<alias>.<name>`.  Members of each kind are used as follows:

| Member | Use |
|--------|-----|
| [constant](constants.md) | `geo.R` |
| [type](types.md) | `<geo.Point>`, `p::geo.Point` |
| [query](queries.md) | `geo.cities` (as an operator or a subquery) |
| [function](functions.md) | `geo.dist(p, q)`, or `&geo.dist` as a function value |
| [operator](operators.md) | `geo.scale 2`, `call geo.scale 2`, or `geo.origin` with no arguments |

A package itself isn't a value.  Where an alias like `geo` is bound, use
`this.geo` to refer to a field named `geo`, e.g., `this.geo.R` is field
`R` of field `geo`.  In a SQL query, a table with the alias `geo` hides the
package, so `geo.R` is column `R` of the table.

A package's declarations see each other and the packages they import but not
the declarations of the query that imports them.  All of a package's
scripts form one scope, so a declaration in one script may refer to
a declaration in another.

A type declared in a package belongs to the
[scope](../types/named.md#scopes-and-versions) given by the package's name in its
manifest, whatever name the package is installed or imported under.
Thus, a type `Point` declared in package `acme.com/geo` is different from a type
`Point` declared in the query or its data, and query results declare it with a
prefix as `geo.Point`.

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

An installed package can't import another by path, since only its own manifest
and scripts are installed, unless it was installed with
[`super get -link`](../../command/get.md).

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
{name:"acme.com/geo",version:"1.0.0",scripts:["src/geo.spq"]}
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

_An operator of a package imported with an alias_
```
echo '{x:1.,y:2.}' | super -s -c '
  import geo as g
  g.scale 3
' -
```
```
scope geo="acme.com/geo"
type geo.Point={x:float64,y:float64}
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
