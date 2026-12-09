# Input

The `super` command and the `super db load` commands take input arguments.

A `super db -c` query can refer to HTTP inputs but not file-system paths
or stdin.

The inputs for the `super` command may be specified either
* within the query itself, e.g., using a
[from](../super-sql/operators/from.md) operator or a
SQL [FROM](../super-sql/sql/from.md) clause,
* as command-line arguments indicated by one more `<path>` parameters, or
* from standard input when the `<path>` argument is specified as dash (`-`).

The `super db load` command does not run a query and
takes input only as `<path>` arguments.

A `<path>` argument can be
* standard input or
* file-system path relative to the directory in which `super` runs, or
* HTTP, HTTPS, or S3 URLs.

Command-line `<path>` arguments are treated as if a
[from](../super-sql/operators/from.md) operator precedes
the provided query, e.g.,
```
super -c "FROM example.json | SELECT a,b,c"
```
is equivalent to
```
super -c "SELECT a,b,c" example.json
```
and both are equivalent to the classic SQL
```
super -c "SELECT a,b,c FROM example.json"
```
When multiple input files are specified, they are processed in the order given as
if the data were provided by a single, concatenated `FROM` clause.

If no input is specified,
the query is fed a single `null` value analogous to SQL's default
input of a single empty row of an unnamed table.  This provides a convenient means
to run standalone examples or compute results like a calculator, e.g.,
```mdtest-command
super -s -c '1+1'
```
is [shorthand](../super-sql/operators/intro.md#shortcuts)
for `values 1+1` and emits
```mdtest-output
2
```

## Format Detection

In general, `super` _just works_ when it comes to automatically inferring
the data formats of its inputs.

For files with a well known extension (like `.json`, `.parquet`, `.sup` etc.),
the format is implied by the extension.

For standard input and for HTTP, HTTPS, and S3 inputs whose path has
no well known extension (e.g., a REST API endpoint), `super` attempts
to detect the format by reading and parsing some of the data.

For other inputs, or
to override these format inference heuristics, `-i` may be used to specify
the input formats of all files or the `(format)` option of a data source
specified in a [from](../super-sql/operators/from.md) operator.
The `(format)` option overrides `-i`.

When `-i` is used, all of the input files must have the same format.
Without `-i`, each file format is determined independently so you can
mix and match input formats.

For example, suppose this content is in a file `sample.csv`:
```mdtest-input sample.csv
a,b
1,foo
2,bar
```
and this content is in `sample.json`
```mdtest-input sample.json
{"a":3,"b":"baz"}
```
then the command
```mdtest-command
super -s sample.csv sample.json
```
would produce this output in the default SUP format
```mdtest-output
{a:1.,b:"foo"}
{a:2.,b:"bar"}
{a:3,b:"baz"}
```
Note that the `line` format cannot be automatically detected and
requires `-i` or `(format line)` for reading.

A UTF-8 [byte order mark](https://en.wikipedia.org/wiki/Byte_order_mark)
(BOM) at the start of text input (CSV, JSON, line, SUP, TSV, or Zeek),
which some Windows applications write, is ignored.

>[!NOTE]
> Parquet requires a seekable input and cannot be operated upon
> when read on standard input.

## JSON Maps

A JSON object may be a record, whose keys are field names, or a map, e.g.,
an object whose keys are IDs, and JSON doesn't say which.  By default, JSON
objects are read as records, so an object of the latter kind becomes a
record with a field for every key, and objects at the same place in
different values have records of many different types.

The `-json.maps` flag causes the objects at a path in the JSON input (e.g.,
the `stars` field of each value or the elements of an array in that field)
to be read as [maps](../super-sql/types/map.md) with string keys
when they look like maps, i.e., there are at least two of them with at least
64 distinct keys and each key appears in at most 10% of the objects on
average (or in only one object on average, as for two objects whose keys
don't overlap).  A lone object with many keys is read as a record since it
could as well be a wide record.  The input is
read in batches and once the objects at a path in a batch are read as maps,
they're read as maps in the batches read after it, though objects at that
path in earlier batches may be records.

The values of a map's keys are [fused](../super-sql/type-fusion.md) as are
the elements of an array, and a key of a map with string keys is
dereferenced with the [dot operator](../super-sql/expressions/dot.md) like a
field, so queries like `stars.u123` or `stars?.u123 ?? 0` work whether
the objects are read as records or maps.

## Type Checking

When possible, the compiler determines the
[fused type](../super-sql/type-fusion.md) of each input to statically
[type check](../super-sql/intro.md#type-checking) the query.
An input whose type isn't determined is _dynamically typed_: it is modeled
as having type [`any`](../super-sql/types/intro.md#the-any-type) and its
type errors are found at run time.

By default,
* a local file is statically typed when its reader can determine its type,
  i.e., BSUP, Parquet, and Arrow, whose types are obtained from their
  metadata, and SUP, whose type is computed by scanning the file,
* other formats (e.g., JSON and CSV), compressed files, and inputs that can't
  be read twice (e.g., standard input, URLs, and cloud objects) are
  dynamically typed, since computing their fused type would require reading
  all of their data before the query runs, and
* database tables are statically typed since the database keeps the fused
  type of each table.

The `-static` flag causes all inputs to be statically typed.  For formats
that don't carry types, the compiler reads each input to compute its fused
type before the query runs.  An input that can be read only once (e.g.,
standard input or an HTTP response) is read into memory and the query then
scans it from memory.  Use `-static` to catch errors in a query over JSON or
CSV, e.g., a misspelled field name, before it runs, at the cost of reading the
input twice.

The `-dynamic` flag causes all inputs to be dynamically typed, so a query
runs even when it has type errors and those errors become
[error values](../super-sql/types/error.md) in its output (or SQL `NULL`
in SQL expressions).  Use `-dynamic` for exploring data with a query that
deliberately mixes types or when the cost of determining the fused type of
an input isn't warranted.

The two flags may not be used together.

For example, the misspelled field `nmae` here is reported only as a runtime
error by default since the input is JSON, which is dynamically typed:
```mdtest-command
echo '{"name":"foo"}' > in.json
super -s -c "values nmae" in.json
```
```mdtest-output
error("no such field nmae")
```
but with `-static`, it's reported as a compile-time error:
```mdtest-command fails
echo '{"name":"foo"}' > in.json
super -s -static -c "values nmae" in.json
```
```mdtest-output
no such field "nmae" at line 1, column 8:
values nmae
       ~~~~
```
