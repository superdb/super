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
Naming the file in SQL instead,
```
super -c "SELECT a,b,c FROM example.json"
```
reads the same data, but SQL
[finds the columns](#json-and-csv-files-in-sql) of a local JSON, CSV, or TSV
file that it names, so this query can also use `*` and a misspelled column in
it is an error.  In the first two queries, the columns of `example.json`
aren't known before the query runs, so `*` is an error and a column that
isn't there is `null`.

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

The values of a map's keys are [fused](../type-fusion.md) as are
the elements of an array, and a key of a map with string keys is
dereferenced with the [dot operator](../super-sql/expressions/dot.md) like a
field, so queries like `stars.u123` or `stars?.u123 ?? 0` work whether
the objects are read as records or maps.

## Type Checking

When possible, the compiler determines the
[fused type](../type-fusion.md) of each input to statically
[type check](../super-sql/intro.md#type-checking) the query.
An input whose type isn't determined is _dynamically typed_: it is modeled
as having type [`any`](../super-sql/types/intro.md#the-any-type) and its
type errors are found at run time.

By default,
* a local file is statically typed when its reader can determine its type,
  i.e., BSUP, Parquet, and Arrow, whose types are obtained from their
  metadata, and SUP, whose type is computed by scanning the file,
* a local JSON, CSV, or TSV file, which may be compressed with gzip, is
  statically typed when it's
  [named in SQL](#json-and-csv-files-in-sql), i.e., in the `FROM` clause or
  a `JOIN` of a `SELECT`,
* a glob of local files in SQL is statically typed when all of the files are,
  while one in a pipe `from` is dynamically typed whatever the files' formats,
* a JSON, CSV, or TSV file named in a pipe
  [`from`](../super-sql/operators/from.md) or on the command line, other
  formats, other compressed files, and inputs that can't be read twice (e.g.,
  standard input, URLs, and cloud objects) are dynamically typed, since
  computing their fused type would require reading all of their data before
  the query runs, and
* database tables are statically typed since the database keeps the fused
  type of each table.

The `-static` flag causes all inputs to be statically typed.  For formats
that don't carry types, the compiler reads each input to compute its fused
type before the query runs.  An input that can be read only once (e.g.,
standard input or an HTTP response) is read into memory and the query then
scans it from memory.  Use `-static` to catch errors in a pipe query over JSON
or CSV, e.g., a misspelled field name, before it runs, at the cost of reading
the input twice.

The `-dynamic` flag causes all inputs to be dynamically typed, so a query
runs even when it has type errors and those errors become
[error values](../super-sql/types/error.md) in its output (or SQL `NULL`
in SQL expressions).  Use `-dynamic` for exploring data with a query that
deliberately mixes types or when the cost of determining the fused type of
an input isn't warranted.

The two flags may not be used together.

For example, the misspelled field `nmae` here is reported only as a runtime
error by default since the input is JSON on the command line, which is
dynamically typed:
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

### JSON and CSV Files in SQL

SQL needs to know the columns of a table to expand `*` or to tell which
table of a join a column is in.  So, when the `FROM` clause or a `JOIN` of a
`SELECT` names a local JSON, CSV, or TSV file, the compiler finds the file's
columns:
* a JSON file with up to 100 MB of data (after it's decompressed, if it's
  compressed) is read in full to compute its fused type, so the query reads
  the file twice, unless the objects in it have so many different sets of
  keys, e.g., because the keys are IDs, that computing the type would take
  more than a few seconds (reading them as [maps](#json-maps) with
  `-json.maps` often avoids this), and
* a CSV or TSV file of any size has the columns in its header, each with type
  [`any`](../super-sql/types/intro.md#the-any-type), and the rest of the file
  isn't read.

For example,
```mdtest-command
echo '{"id":1,"name":"foo"}' > names.json
printf 'name,score\nfoo,95\n' > scores.csv
super -s -c "SELECT * FROM names.json JOIN scores.csv USING (name)"
```
```mdtest-output
{name:"foo",id:1,score:95.}
```

This means that SQL over such a JSON file is type checked: a type
error, like a misspelled column or adding a number to a string, stops the
query before it runs.  The same query over a larger file isn't type checked:
it runs, and its type errors become error values or nulls in the output.  For
example, this is an error because the file is small,
```mdtest-command fails
echo '{"id":1,"name":"foo"}' > names.json
super -s -c "SELECT nmae FROM names.json"
```
```mdtest-output
"nmae" is not a column or table at line 1, column 8:
SELECT nmae FROM names.json
       ~~~~
```
while over a larger file, or with `-dynamic`, it runs:
```mdtest-command
echo '{"id":1,"name":"foo"}' > names.json
super -s -dynamic -c "SELECT nmae FROM names.json"
```
```mdtest-output
{nmae:null}
```
Use `-dynamic` likewise when only some of a column's values have the type that
a query expects, e.g., `WHERE id='x'` when some IDs are numbers and others are
strings.

For a CSV file, a misspelled column is an error before the query runs
whatever the file's size, but the types of the columns' values aren't checked.

A [glob](../super-sql/queries.md#glob) in a `FROM` or `JOIN` is a table of
all the files it matches, with the columns of all of them, i.e., its type is the
fused type of the files' types.  A column that a file doesn't have is `null` in
that file's rows.  For example,
```mdtest-command
printf 'id,name\n1,foo\n' > day_1.csv
printf 'id,city\n2,NYC\n' > day_2.csv
super -s -c "SELECT * FROM day_*.csv ORDER BY id"
```
```mdtest-output
{id:1.,city:null,name:"foo"}
{id:2.,city:"NYC",name:null}
```
The files can have different formats, and a glob that matches one file is the
same as that file's name.  The limits on reading JSON files apply to all of the
JSON files that a glob matches as if they were one file, so they may have up to
100 MB of data together.  Files with no values are skipped.  If the type of any
other file isn't known, neither is the glob's, and an error that says so names
the file.

A query that needs the columns of an input whose type isn't known, like a
larger JSON file or standard input, is an error that says why they aren't
known and what to do.  For example,
```mdtest-command fails
echo '{"id":1,"name":"foo"}' | super -s -c "SELECT *" -
```
```mdtest-output
SELECT * needs to know the columns, and finding them means reading all of standard input first at line 1, column 8:
SELECT *
       ~
You can:
  read it anyway:   super -static -c "..."
```
If you query a large file more than once, convert it to BSUP, which has its
type, so its columns are known without reading it first:
```
super -o events.bsup events.json
```
