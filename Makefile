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
	ztest mdtest test-ci bench import-tests book markdown-lint clean

# Release build of super at target/release/super.
build:
	cargo build --release -p super

# Install super in $(BINDIR) as `super`.  This shadows Go's super if
# $(BINDIR) comes first in PATH; see install-superust.
install:
	cargo install --path crates/super

# Install super in $(BINDIR) as `superust`, alongside Go's super.
install-superust: build
	mkdir -p $(BINDIR)
	cp target/release/super $(BINDIR)/superust

fmt:
	cargo fmt --all
	cargo fmt $(PATCH_IANA)

# The iana-time-zone stand-in (a [patch], outside the workspace).
PATCH_IANA = --manifest-path port/patches/iana-time-zone/Cargo.toml

fmt-check:
	cargo fmt --all --check
	cargo fmt $(PATCH_IANA) --check

lint:
	cargo clippy --workspace --all-targets -- -D warnings
	cargo clippy $(PATCH_IANA) --all-targets --target-dir target -- -D warnings

# Randomized tests run at a small, random scale.
test: bin/rustfs
	SUPER=$(SUPER) cargo test --workspace
	cargo test $(PATCH_IANA) --target-dir target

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

# The book, in book/book, built with mdbook.  Its playground script is
# bundled with esbuild (from npm).  The playground runs Go's super
# compiled to Wasm (book/src/super.wasm), which only `make -C book` in a
# Go tree builds; without it the book builds, but its playground
# examples don't run.
book:
	cd book && npm install --no-save && \
	  ./node_modules/.bin/esbuild --bundle --outfile=super-example.bundle.js \
	    super-example/super-example.js
	$(MDBOOK) build book

# The book's Markdown lint, as Go ran it (the markdown-lint workflow,
# which also runs `make -C book codespell`).  The rest of this repo's
# Markdown isn't linted.
markdown-lint:
	npm install --no-save markdownlint-cli@0.35.0
	npx markdownlint --ignore-path .gitignore book

clean:
	cargo clean
