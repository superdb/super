# Installation

SuperDB is downloadable software available as a single binary embodied
in the [super](../command/super.md) command.  This software includes support
for [SuperSQL](../super-sql/intro.md),
SuperDB's new query language for super-structured data.

Several options for installation are available:
* download and install pre-built binaries via links on the
  [GitHub Releases page](https://github.com/superdb/super/releases),
* automatically install a pre-built binary with a
  [package manager](#package-managers), or
* [build from source code](#building-from-source).

To install the SuperDB Python client, see the
[Python library documentation](../dev/libraries/python.md).

## Package Managers

### Homebrew

On macOS and Linux, you can use [Homebrew](https://brew.sh/) to install `super`:

```bash
brew install super
```

### WinGet

On Windows, you can use [WinGet](https://learn.microsoft.com/en-us/windows/package-manager/winget/) to install `super`:

```powershell
winget install SuperDB.super
```

## Building From Source

With Rust installed, you can easily build the latest `super` from source:

```bash
cargo install --locked --bin super --git https://github.com/superdb/super --rev origin/main super
```

This installs the `super` binary in `$HOME/.cargo/bin`.

>[!TIP]
> If you don't have Rust installed, download and install it with
> [rustup](https://rustup.rs). The current stable version of Rust is
> required, along with a C compiler.

If you'd like to work on `super` itself, see the
[contributing guide](https://github.com/superdb/super/blob/main/CONTRIBUTING.md#development).

## Try It

Once installed, run a [quick test](hello-world.md).
