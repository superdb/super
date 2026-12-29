#!/bin/sh
# Usage: port/set-go-version.sh DIR
#
# Makes the Go super tree in DIR, before it's built, read and write the BSUP
# version of this repository instead of its own.  Go's super is frozen at
# port/SUPER_PIN, and a different version is an error, but the formats differ
# only for types in scopes, which the comparisons with Go don't use.
set -e
rs=$(dirname "$0")/../crates/superdb/src/bsup/mod.rs
major=$(sed -n 's/^pub const VERSION_MAJOR: u8 = \([0-9]*\);$/\1/p' "$rs")
minor=$(sed -n 's/^pub const VERSION_MINOR: u16 = \([0-9]*\);$/\1/p' "$rs")
case "$major,$minor" in
,* | *,)
	echo "$0: can't find the version in $rs" >&2
	exit 1
	;;
esac
want="var CurrentVersion = Version{$major, $minor}"
sed "s/^var CurrentVersion = .*/$want/" "$1/bsup/version.go" > "$1/bsup/version.go.new"
mv "$1/bsup/version.go.new" "$1/bsup/version.go"
grep -qxF "$want" "$1/bsup/version.go" || {
	echo "$0: can't set the version in $1/bsup/version.go" >&2
	exit 1
}
