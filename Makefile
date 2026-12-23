# A cheat sheet of the cargo commands for common tasks.  Cargo and
# `cargo xtask` do the work; these targets only name the commands.
#
# The tests compare against Go's super: SUPER is the Go binary, built at
# the commit in port/SUPER_PIN.  Without it, the comparison tests pass
# without checking anything.  The ztests and the book live in this repo
# (ztests/ and book/, copied from Go's tree by `make import-tests`), so
# the tests don't need Go's source tree.  Override the variables on the
# command line, e.g. `make test SUPER=...`.

SUPER ?= $(HOME)/repo/super-pin/dist/super
# The Go tree that import-tests copies from.
GO_TREE ?= $(HOME)/repo/super-pin
# Where install-superust puts the binary.
BINDIR ?= $(HOME)/.cargo/bin
MDBOOK ?= mdbook

.PHONY: build install install-superust fmt fmt-check lint test test-full \
	ztest mdtest test-ci test-release bench import-tests book wasm test-wasm \
	test-single-thread markdown-lint clean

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

# Randomized tests run at a small, random scale.
test: bin/rustfs
	SUPER=$(SUPER) cargo test --workspace
	cargo test $(PATCH_IANA) --target-dir target
	cargo test $(PATCH_ZSTD) --target-dir target
	$(MAKE) test-single-thread

# The runtime's tests on its single-threaded build, which the
# WebAssembly build uses (tests that need threads are ignored there).
# Without Go's super (as in CI's wasm job), SUPER is unset, so the tests
# that compare with it skip.
test-single-thread:
	$(if $(wildcard $(SUPER)),SUPER=$(SUPER),env -u SUPER) cargo test -p superdb-runtime --no-default-features --features single-thread

# Randomized tests run at full scale, as deep reviews do.
test-full: bin/rustfs
	SUPER=$(SUPER) SUPER_TEST_SCALE=full cargo test --workspace

# The ztests in ztests/, checked against port/ztests.pass.
ztest: bin/rustfs
	SUPER=$(SUPER) cargo xtask ztest --check

# The book examples in book/, run with the Rust super and checked against
# port/mdtest.pass, mdtest.skip and mdtest.pending.
mdtest:
	cargo xtask mdtest --check

# What CI runs.
test-ci: fmt-check lint test ztest mdtest

# Half of the release's gate (.github/workflows/release.yaml): test-ci's
# fmt, lint and tests without Go's super, so with SUPER unset the
# comparisons with Go don't run.  The gate's other half runs `make ztest`
# and `make mdtest` with the Go tree and super at port/SUPER_PIN, which
# the ztests still need to compile their queries and mdtest to go-vet the
# book's Go examples (SUPER_SRC).
test-release: fmt-check lint
	env -u SUPER cargo test --workspace
	cargo test $(PATCH_IANA) --target-dir target
	cargo test $(PATCH_ZSTD) --target-dir target
	env -u SUPER cargo test -p superdb-runtime --no-default-features --features single-thread

# Time and memory of target/release/super against Go's on the benchmark
# set (port/notes/memory.md), with the peak live heap from a build with
# the heap-stats feature.  Its data goes in ~/.cache/super-bench.
bench: build
	cargo build --release -p super --features heap-stats --target-dir target/heap-stats
	cargo build --release -p xtask
	target/release/xtask bench --go $(SUPER) --max-load 2 \
		--heap heap=target/heap-stats/release/super

# Refresh ztests/ and book/ from the Go tree in GO_TREE (a git checkout),
# and set port/SUPER_PIN to its commit.
import-tests:
	cargo xtask import-tests --from $(GO_TREE)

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
# native super's output (SUPER_RS, built here), its JavaScript API's tests
# pass, and so do the runtime's tests on one thread.
SUPER_RS ?= target/release/super

wasm:
	crates/superdb-wasm/build.sh

test-wasm: wasm
	cargo build --release -p super
	node crates/superdb-wasm/tests/book.mjs target/superdb-wasm/pkg $(SUPER_RS) book
	node --expose-gc crates/superdb-wasm/tests/api.mjs target/superdb-wasm/pkg
	$(MAKE) test-single-thread

# The book's Markdown lint, as Go ran it (the markdown-lint workflow,
# which also runs `make -C book codespell`).  The rest of this repo's
# Markdown isn't linted.
markdown-lint:
	npm install --no-save markdownlint-cli@0.35.0
	npx markdownlint --ignore-path .gitignore book

clean:
	cargo clean
