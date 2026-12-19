# A cheat sheet of the cargo commands for common tasks.  Cargo and
# `cargo xtask` do the work; these targets only name the commands.
#
# The tests compare against Go's super.  SUPER is the Go binary and
# SUPER_SRC its source tree, checked out at the commit in port/SUPER_PIN.
# Without them, the comparison tests pass without checking anything.
# Override them on the command line, e.g. `make test SUPER=...`.

SUPER ?= $(HOME)/repo/super-pin/dist/super
SUPER_SRC ?= $(HOME)/repo/super-pin
# Where install-superust puts the binary.
BINDIR ?= $(HOME)/.cargo/bin

GO_ENV = SUPER=$(SUPER) SUPER_SRC=$(SUPER_SRC)

.PHONY: build install install-superust fmt fmt-check lint test test-full \
	ztest test-ci bench clean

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
test:
	$(GO_ENV) cargo test --workspace
	cargo test $(PATCH_IANA) --target-dir target

# Randomized tests run at full scale, as deep reviews do.
test-full:
	$(GO_ENV) SUPER_TEST_SCALE=full cargo test --workspace

# The ztests and book examples, checked against port/ztests.pass.
ztest:
	SUPER=$(SUPER) cargo xtask ztest --check

# What CI runs.
test-ci: fmt-check lint test ztest

# Time and memory of target/release/super against Go's on the benchmark
# set (port/notes/memory.md), with the peak live heap from a build with
# the heap-stats feature.  Its data goes in ~/.cache/super-bench.
bench: build
	cargo build --release -p super --features heap-stats --target-dir target/heap-stats
	cargo build --release -p xtask
	target/release/xtask bench --go $(SUPER) --max-load 2 \
		--heap heap=target/heap-stats/release/super

clean:
	cargo clean
