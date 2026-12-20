# ztests

The ztests of super, and the data they read, copied from Go's tree at
the commit in `port/SUPER_PIN` by `cargo xtask import-tests` (or
`make import-tests`).  Don't edit them here before cutover: a re-import
overwrites them, except the files listed in `KEEP` in
`crates/xtask/src/import.rs`.

Paths mirror Go's tree: Go's `runtime/ztests/op/count.yaml` is
`ztests/runtime/ztests/op/count.yaml`.  So a test's id (its path relative
to this directory, as in `port/ztests.pass`) is the same as in Go, and
the relative paths in the tests (`source: ../../testdata/babble.sup`)
work unchanged.

What's here: every file except Go code (`*.go`) under a directory named
`ztests` or `testdata` in Go's tree, plus `compiler/parser/valid.spq`,
`compiler/parser/invalid.spq` (the parser tests in superdb-compiler) and
`sup/test.sup` (read by xtask's SUP test).  The book is in `../book`.

Run them with `cargo xtask ztest` (see PORT.md, "Testing").
