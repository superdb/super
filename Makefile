# A cheat sheet of the cargo commands for common tasks.  Cargo and
# `cargo xtask` do the work; these targets only name the commands.
#
# The tests compare against Go's super: SUPER is the Go binary, built at
# the commit in port/SUPER_PIN.  Without it, the comparison tests pass
# without checking anything.  The ztests and the book live in this repo
# (ztests/ and book/), so the tests don't need Go's source tree.  Override
# the variables on the command line, e.g. `make test SUPER=...`.
#
# Which tests to run:
#
#   make test-quick  Before every pull request; its CI runs the same.
#   make test-ci     The complete gate, for risky changes: threading,
#                    storage, file formats, the optimizer.
#   make test-full   The tests with every random case they have, which
#                    the nightly workflow runs (nightly.yaml).

SUPER ?= $(HOME)/repo/super-pin/dist/super
# Where install-superust puts the binary.
BINDIR ?= $(HOME)/.cargo/bin
MDBOOK ?= mdbook

# Runs the test programs side by side (see crates/testrun).
TESTRUN = cargo run --quiet -p testrun --
# For the comparison tests' environment: SUPER if it's there.  With none at
# the default path or with `SUPER=` they skip, but a SUPER that was given
# must exist.
GO_SUPER = $(or $(wildcard $(SUPER)),$(if $(filter-out file,$(origin SUPER)),$(if $(SUPER),$(error SUPER=$(SUPER) does not exist))))
SUPER_ENV = $(if $(GO_SUPER),SUPER=$(SUPER),env -u SUPER)
XTASK = cargo xtask
RUST_SUPER =
# The options of a make that runs all of its targets even if one fails, so
# that one run shows every failure.  They run the ztests and the book with the super and xtask
# that the workspace's tests build, rather than build both again, and don't
# run them if those don't build.
BINS = $(or $(CARGO_TARGET_DIR),target)/debug
RUN_ALL = -k -j1 BUILT=build-tests XTASK=$(BINS)/xtask RUST_SUPER=$(BINS)/super

.PHONY: build install install-superust fmt fmt-check lint build-tests test \
	test-workspace test-quick test-quick-tests test-quick-workspace \
	test-full test-patches test-patch-iana test-patch-zstd \
	test-single-thread ztest ztest-no-go mdtest \
	test-ci test-release bench book wasm test-wasm markdown-lint clean

# Release build of super at target/release/super.
build:
	cargo build --release -p super

# Install super in $(BINDIR) as `super`.  This shadows Go's super if
# $(BINDIR) comes first in PATH; see install-superust.
install:
	cargo install --locked --bin super --path crates/super

# Install super in $(BINDIR) as `superust`, alongside Go's super.
install-superust: build
	mkdir -p $(BINDIR)
	cp target/release/super $(BINDIR)/superust

fmt:
	cargo fmt --all
	cargo fmt $(PATCH_IANA)
	cargo fmt $(PATCH_ZSTD)
	cargo fmt $(WASM)

# The iana-time-zone stand-in (a [patch], outside the workspace).
PATCH_IANA = --manifest-path port/patches/iana-time-zone/Cargo.toml
# The zstd stand-in for WebAssembly (a [patch] of crates/superdb-wasm).
PATCH_ZSTD = --manifest-path port/patches/zstd-ruzstd/Cargo.toml
# The engine for browsers, a workspace of its own (see its Cargo.toml).
WASM = --manifest-path crates/superdb-wasm/Cargo.toml

fmt-check:
	cargo fmt --all --check
	cargo fmt $(PATCH_IANA) --check
	cargo fmt $(PATCH_ZSTD) --check
	cargo fmt $(WASM) --check

# The runtime's single-threaded build (its single-thread feature, which
# the WebAssembly build uses) is linted natively too, and the engine for
# browsers for its target.
lint:
	cargo clippy --workspace --all-targets -- -D warnings
	cargo clippy -p superdb-runtime --no-default-features --features single-thread --all-targets -- -D warnings
	cargo clippy $(PATCH_IANA) --all-targets --target-dir target -- -D warnings
	cargo clippy $(PATCH_ZSTD) --all-targets --target-dir target -- -D warnings
	cargo clippy $(WASM) --target wasm32-unknown-unknown --target-dir target -- -D warnings

build-tests:
	cargo test --workspace --no-run

# Randomized tests run a small number of cases.
test:
	$(MAKE) $(RUN_ALL) test-workspace test-patches test-single-thread

test-workspace: bin/rustfs
	$(if $(SUPER),SUPER=$(SUPER),env -u SUPER) $(TESTRUN) --workspace

test-patches: test-patch-iana test-patch-zstd

test-patch-iana:
	cargo test $(PATCH_IANA) --target-dir target

test-patch-zstd:
	cargo test $(PATCH_ZSTD) --target-dir target

# The runtime's tests on its single-threaded build, which the
# WebAssembly build uses (tests that need threads are ignored there).
test-single-thread:
	$(SUPER_ENV) $(TESTRUN) -p superdb-runtime --no-default-features --features single-thread

# What a pull request's CI runs: test-ci with fewer cases in the slowest
# tests and without the single-threaded build's.  Without Go's super, it
# says that it skipped the comparisons, and the ztests run on the Rust
# super alone.
test-quick: fmt-check lint
	$(MAKE) test-quick-tests

# test-quick without the formatting check and lint, which CI runs in
# another job.
test-quick-tests:
	$(MAKE) $(RUN_ALL) test-quick-workspace test-patches $(if $(GO_SUPER),ztest,ztest-no-go) mdtest

test-quick-workspace: bin/rustfs
	$(SUPER_ENV) SUPER_TEST_SCALE=quick $(TESTRUN) --workspace

# The workspace's tests with every random case they have.
test-full: bin/rustfs
	SUPER=$(SUPER) SUPER_TEST_SCALE=full $(TESTRUN) --workspace

# The ztests in ztests/, checked against port/ztests.pass.
ztest: bin/rustfs $(BUILT)
	SUPER=$(SUPER) $(XTASK) ztest --check $(if $(RUST_SUPER),--rust-super $(RUST_SUPER))

# The ztests with the Rust super compiling their queries as well as
# running them, where the ztest target has Go's compile them.  It leaves
# out one that passes only with Go's: Rust's `-static` doesn't see the
# types that standard input declares.
ztest-no-go: bin/rustfs $(BUILT)
	@echo "No Go super at SUPER=$(SUPER): the ztests run on the Rust super alone"
	$(if $(RUST_SUPER),,cargo build -p super)
	grep -v '^sup/ztests/named-none.yaml/4 ' port/ztests.pass > $(BINS)/ztests-no-go.pass
	$(XTASK) ztest --check --runtime go --super $(or $(RUST_SUPER),$(BINS)/super) --pass-list $(BINS)/ztests-no-go.pass

# The book examples in book/, run with the Rust super and checked against
# port/mdtest.pass, mdtest.skip and mdtest.pending.
mdtest: $(BUILT)
	$(XTASK) mdtest --check $(if $(RUST_SUPER),--super $(RUST_SUPER))

# The complete gate.
test-ci: fmt-check lint
	$(MAKE) $(RUN_ALL) test-workspace test-patches test-single-thread ztest mdtest

# Half of the release's gate (.github/workflows/release.yaml): test-ci's
# fmt, lint and tests without Go's super, so with SUPER unset the
# comparisons with Go don't run.  The gate's other half runs `make ztest`
# and `make mdtest` with the Go tree and super at port/SUPER_PIN, which
# the ztests still need to compile their queries and mdtest to go-vet the
# book's Go examples (SUPER_SRC).
test-release: fmt-check lint
	$(MAKE) $(RUN_ALL) test-workspace test-patches test-single-thread SUPER=

# Time and memory of target/release/super against Go's on the benchmark
# set (port/notes/memory.md), with the peak live heap from a build with
# the heap-stats feature.  Its data goes in ~/.cache/super-bench.
bench: build
	cargo build --release -p super --features heap-stats --target-dir target/heap-stats
	cargo build --release -p xtask
	target/release/xtask bench --go $(SUPER) --max-load 2 \
		--heap heap=target/heap-stats/release/super

# The S3 server for the S3 tests, which skip without it: the release
# Go's CI uses, fetched as Go's Makefile fetches it.
bin/rustfs: Makefile
	arch=$$(uname -m | sed -e s/^arm/aarch/) \
	os=$$(uname -s | sed -e s/^Darwin/macos/ | tr A-Z a-z) && \
	  [ $$os != linux ] || libc=-musl && \
	  url=https://github.com/rustfs/rustfs/releases/download/1.0.0-rc.5/rustfs-$${os}-$${arch}$${libc}-latest.zip && \
	  echo $$url && \
	  curl -Lf --create-dirs -o $@.zip $$url
	unzip -oq $@.zip -d $(@D)
	touch -c $@

# The book, in book/book, built with mdbook.  Its playground runs the
# Rust engine compiled to WebAssembly (book/src/super.wasm, from
# crates/superdb-wasm), with its script bundled with esbuild (from npm):
# `make -C book` builds both (see book/Makefile).  No Go is needed.
book:
	$(MAKE) -C book
	$(MDBOOK) build book

# The engine for browsers (crates/superdb-wasm), in target/superdb-wasm/pkg,
# and its checks: every book example run through it in Node matches the
# native super's output (SUPER_RS, built here) and its JavaScript API's
# tests pass.  test-single-thread runs the runtime's tests on one thread.
SUPER_RS ?= target/release/super

wasm:
	crates/superdb-wasm/build.sh

test-wasm: wasm
	cargo build --release -p super
	node crates/superdb-wasm/tests/book.mjs target/superdb-wasm/pkg $(SUPER_RS) book
	node --expose-gc crates/superdb-wasm/tests/api.mjs target/superdb-wasm/pkg

# The book's Markdown lint, as Go ran it (the markdown-lint workflow,
# which also runs `make -C book codespell`).  The rest of this repo's
# Markdown isn't linted.
markdown-lint:
	npm install --no-save markdownlint-cli@0.35.0
	npx markdownlint --ignore-path .gitignore book

clean:
	cargo clean
