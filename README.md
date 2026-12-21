# super-rs

Rust support for [SuperDB](https://superdb.org), and the home of the port
of SuperDB's Go `super` command to Rust (see [PORT.md](PORT.md) for the
plan).

This repo is a Cargo workspace whose crates are in `crates/`:

* [`superdb`](crates/superdb) reads and writes Super Binary (BSUP), with
  serde support, and formats SUP.  See its [README](crates/superdb/README.md).

From the workspace root, `cargo test` tests every crate, and
`cargo test -p superdb` tests just `superdb`.

The [Makefile](Makefile) names the cargo commands for common tasks:
`make test-ci` runs what CI runs, and `make install-superust` installs
the `super` binary as `superust`, alongside Go's `super`.
