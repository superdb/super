# super get

```
super get [ options ] source
super get -u name[@version]
```

## Options

* `-as` install under this name instead of the last element of the name in the package's manifest
* `-link` install a local package in place instead of copying it (default "false")
* `-q` quiet mode (default "false")
* `-u` replace an installed version or reinstall a package by name (default "false")
* [Global Options](options.md#global)

## Description

The `super get` command installs a package of SuperSQL declarations
in the package cache so queries can [import](../super-sql/declarations/imports.md)
it.

### Packages

A package is a directory with a manifest named `package.sup` at its root.
The manifest is a [SUP](../formats/sup.md) record with these fields:

| Field         | Description |
|---------------|-------------|
| `name`        | the package name, e.g., `acme.com/geo` (required) |
| `version`     | the version, of the form `MAJOR.MINOR.PATCH` (required) |
| `description` | a description of the package (optional) |
| `scripts`     | an array of the paths of the package's scripts, relative to its root (required) |

The package name is a path that begins with a host, like the
[scope](../formats/model.md#31-scopes) of a type, and is the scope of the types
that the package declares.  Use a host you control so that your types are
different from other people's.  Nothing is looked up at the host.

A package is installed, and imported by queries, under the last element of its
name, e.g., `geo` for `acme.com/geo`.  The last element must be an
identifier other than `this`, `NaN`, `Inf`, or `true`, `false`, `null`, `none`,
or `missing` in any case.

A package must have at least one script.  A script may contain only [declarations](../super-sql/declarations/intro.md).

For example, this package has one script:
```
geo/
├── package.sup
└── src/
    └── geo.spq
```
where `package.sup` is
```
{name:"acme.com/geo",version:"1.0.0",description:"geometry functions",scripts:["src/geo.spq"]}
```

### Sources

The source of a package can be:

| Source | Description |
|--------|-------------|
| `/path`, `./path`, `../path`, `~/path` | a local directory |
| `github.com/owner/repo[/dir][@ref]` | a directory of a GitHub repository at a branch, tag, or commit (default: the default branch) |
| `https://github.com/owner/repo/tree/ref/dir` | the same, as the URL of a GitHub web page |
| `gist.github.com/[user/]id[@revision]` | a GitHub Gist (default: its latest revision) |

A local path must begin with `/`, `.`, or `~` so that it isn't mistaken
for a remote source.

Packages are fetched from GitHub with its REST API, so `git` isn't needed.
Set the `GITHUB_TOKEN` environment variable to read private repositories
or Gists or to raise GitHub's rate limit.

A Gist can't have directories, so its scripts are at its root, e.g.,
`scripts:["geo.spq"]`.

### The package cache

`super get` installs packages in the `packages` directory of the
SuperDB home directory, which is `$SUPER_HOME` or, if that isn't set,
`~/.super`.  The manifest of each installed version and the scripts it
lists, but no other files, are copied to the version's own directory,
`packages/name/version`, and `packages/index.sup` lists the versions.

Before installing a package, `super get` checks that its manifest is valid
and that its scripts parse and their declarations bind.  As in a query, the
bodies of constants, functions, operators, and named queries are compiled
only when a query uses them, so errors in them are reported then.  The
packages it imports by name must already be installed.

More than one version of a package may be installed.  Installing a version
that's already installed is an error unless `-u` is given, in which case the
installed copy is replaced.  `super get -u` with a package name instead of
a source reinstalls the highest installed version matching
`name[@version]`, where `version` may be partial (e.g., `geo@1`
matches any `1.x.x` version), from the source it was installed from.  If
the source now holds a different version, that version is installed alongside
the others.

The versions installed under a name must all be of one package, so it's an
error to install, e.g., `other.com/geo` when `acme.com/geo` is installed as
`geo`.  Names may not differ only in case, so `acme.com/Geo` conflicts with
`geo` too.  With `-as`, a package is installed under a name of your choosing, which
avoids such a conflict.  The types it declares are the same under any name.

With `-link`, a local package is used in place, so changes to it take
effect without reinstalling it.  Removing a linked package
doesn't remove its directory.

Use [`super pkg`](pkg.md) to list and remove installed packages.

## Examples

---

_Install a local package_
```
super get ./geo
```
```
geo@1.0.0 installed from /home/user/geo
```

---

_Install a package from a directory of a GitHub repository at a tag_
```
super get github.com/example/spq-packages/geo@v1.0.0
```

---

_Link a package you're developing_
```
super get -link ./geo
```
```
geo@1.0.0 linked to /home/user/geo
```
