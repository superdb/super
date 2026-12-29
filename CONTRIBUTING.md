# Contributing

Thank you for your interest in SuperDB!

SuperDB is early in its life cycle and will be expanding quickly.  Please star and/or
watch the repo so you can follow and track our progress.

## Talk to us first

The best way to start is a conversation.  Come talk to us on
[Slack](https://superdb.org/join-slack) about what you're using SuperDB for
and what's getting in your way.  [Issues](https://github.com/superdb/super/issues)
are also welcome for bug reports and feature requests.  Either way, the most
helpful thing you can tell us is the real-world use case behind your request.

## Pull requests

Please don't open a pull request until a maintainer has agreed to the change and
your approach, on Slack or in an issue.

Writing the code for a fix is rarely the hard part for us.  The hard part is
deciding what the right fix is, making sure it fits the design of the language and
the rest of the system, and reviewing it.  A pull request we haven't discussed
adds review work without saving us that effort.

Pull requests that weren't discussed first may be closed without review.  This isn't
a judgment of you or your code.  If you have a real need behind the change, tell us
about it on Slack and we'll go from there.  We may also fix an issue ourselves even
when a pull request for it exists.

## Using AI tools

You're welcome to use AI tools.  We use them too.  If you do:

* Say so in the pull request description, along with which tools you used and how
  you checked the result (for example, the tests you ran and any reviews you did).
* Make sure you understand the change and can answer questions about it yourself.
* Write issues, pull request descriptions, and comments yourself, or edit what a
  tool wrote so it's short and accurate.
* Don't let an agent open issues or pull requests, or post comments, without a
  person approving each one.
* Don't point an agent at our issue list, or at many projects at once, to generate
  pull requests for problems that don't affect you.

If you use an AI coding agent, it should follow [AGENTS.md](AGENTS.md).

## Development

SuperDB is written in Rust.  This repository is a Cargo workspace whose crates
are in `crates/`, and it builds with the current stable Rust, which
[rustup](https://rustup.rs) installs.  The `superdb` library crate also
supports Rust 1.75, as its `rust-version` says.  Dependency versions are pinned
in `Cargo.lock`, so commit it along with any change to a `Cargo.toml`.

The [Makefile](Makefile) names the cargo commands for common tasks, and its
comments explain each one.  `make build` builds `super` at
`target/release/super`, and `make install` installs it with `cargo install`.

### Testing

Before any PRs are merged to main, all tests must pass.  To run what a pull
request's CI runs, execute:
```
make test-quick
```

That checks formatting, runs clippy, and runs the tests in each crate, the
ztests in `ztests/` (`make ztest`), and the book's examples (`make mdtest`).
The slowest tests run fewer cases than they have.  There are two larger suites:

* `make test-ci` is the complete gate.  Run it before proposing a risky change:
  one to threading, storage, a file format, or the optimizer.  It runs the
  slowest tests' usual cases, and the runtime's tests again on its
  single-threaded build.
* The [nightly workflow](.github/workflows/nightly.yaml) runs every random case
  (`make test-full`), the single-threaded build, and the engine for browsers.
  A rare bug can be on main for up to a day before it's found there.  A
  maintainer can run it on a branch by hand.

The S3 tests need [rustfs](https://github.com/rustfs/rustfs), which the
Makefile downloads.

Many tests compare their results with those of the Go implementation of
`super`, built at the commit in `port/SUPER_PIN`, which is in this repository's
history.  Building it requires [Go](https://go.dev/dl/) 1.27 or later.  It has to
read and write this repository's version of BSUP, so set the version before you
build it, and again whenever the version changes:
```
git worktree add ../super-pin $(cat port/SUPER_PIN)
port/set-go-version.sh ../super-pin
make -C ../super-pin build
make test-quick SUPER=$PWD/../super-pin/dist/super SUPER_SRC=$PWD/../super-pin
```

The Makefile's default `SUPER` is `~/repo/super-pin/dist/super`, so with the
worktree there, `SUPER=` isn't needed.  Without Go's `super`, `make test-quick`
says that it skipped the comparisons: the crates' tests that make them pass
without checking anything.  The ztests don't use it.  Without `SUPER_SRC`, the
book's Go examples aren't checked.
