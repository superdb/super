# super pkg

```
super pkg sub-command [ options ] [ arguments ]
```

The `super pkg` command manages the packages installed by
[`super get`](get.md).  Its sub-commands are:
* [super pkg list](#super-pkg-list) lists installed packages.
* [super pkg rm](#super-pkg-rm) removes installed packages.

## super pkg list

```
super pkg list [ name[@version] ]
```

### Options

* [Global Options](options.md#global)

### Description

The `list` sub-command lists the installed versions of packages with their
sources.  For a package from GitHub, the commit installed follows its source
in parentheses, and a linked package is marked `(linked)`.

With an argument, only the versions matching `name` or
`name@version` are listed, where `version` may be partial
(e.g., `geo@1` matches any `1.x.x` version).

### Examples

```
super pkg list
```
```
geo     1.0.0  /home/user/geo
geo     1.1.0  /home/user/geo (linked)
shapes  2.0.0  github.com/example/spq-packages/shapes@v2.0.0 (0123456789ab)
```

## super pkg rm

```
super pkg rm [ options ] name[@version] ...
```

### Options

* `-q` quiet mode (default "false")
* [Global Options](options.md#global)

### Description

The `rm` sub-command removes the installed versions of each package that
match `name` or `name@version`, where `version` may be partial.
For example, `geo` removes all versions of `geo`,
`geo@1` removes all `1.x.x` versions, and `geo@1.2.3` removes
just that version.

Removing a linked package doesn't remove its directory.

### Examples

```
super pkg rm geo@1
```
```
geo@1.0.0 removed
geo@1.1.0 removed
```
