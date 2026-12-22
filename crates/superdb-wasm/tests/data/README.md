Inputs for `api.mjs`:

- `arrays-3000.bsup.gz`: `[[[…1…]]]` nested 3,000 deep, as BSUP, written
  by Go's `super -f bsup`, gzipped.
- `records-3000.parquet.gz`: `{"a":{"a":…1…}}` nested 3,000 deep, as
  Parquet, written by Go's `super -f parquet`, gzipped.
- `a12.parquet`: `{a:1}` and `{a:2}` as Parquet, written by Go's `super`.
- `ladder-600.bsup.gz`: 600 records, the kth `{a:…"s"…}` nested k deep,
  as BSUP, written by this repo's native `super -f bsup`, gzipped.
