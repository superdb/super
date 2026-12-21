#!/bin/bash
# Packages the release from the binaries in BIN (BIN/<platform>/super or
# super.exe, signed or not) into DIST, as release.yaml's package and
# publish jobs both do:
#
#   package.sh VERSION BIN DIST
#
# It writes acknowledgments.txt (this repo's, then the licenses of the
# crates in the binaries), the archives and super-checksums.txt, and the
# release notes in notes.md.  It needs cargo and the committed Cargo.lock.
set -euo pipefail
version=$1 bin=$2 dist=$3

chmod 755 "$bin"/*/super*
find "$bin" -type f | sort

cargo fetch --locked
python3 release/acknowledgments.py \
    x86_64-unknown-linux-musl aarch64-unknown-linux-musl \
    x86_64-apple-darwin aarch64-apple-darwin \
    x86_64-pc-windows-msvc aarch64-pc-windows-msvc > acknowledgments.new
mv acknowledgments.new acknowledgments.txt
wc -c acknowledgments.txt

python3 release/package.py "$version" "$bin" "$dist"
cat "$dist/super-checksums.txt"
(cd "$dist" && sha256sum -c super-checksums.txt)

# Go's release notes began with this line, and the changes were added by
# hand.
anchor=$(echo "$version" | tr -d .)
echo "View [change log](CHANGELOG.md#$anchor)." > notes.md
cat notes.md
