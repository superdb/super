#!/bin/bash
# Checks a release binary on the platform it was built for:
#
#   check-binary.sh PLATFORM DIR VERSION
#
# DIR holds super (super.exe on Windows) for PLATFORM (e.g., linux-amd64).
# It must report VERSION, run a query, and depend on nothing a bare system
# lacks: a Linux binary is static, a macOS one links only system libraries,
# and a Windows one imports no C runtime DLLs (it's linked with the static
# CRT).
set -euo pipefail
platform=$1 dir=$2 version=$3
exe=$dir/super
case $platform in windows-*) exe=$dir/super.exe ;; esac

fail() { echo "check-binary: $platform: $*" >&2; exit 1; }

ls -l "$exe"
got=$("$exe" -version | tr -d '\r')
[ "$got" = "Version: $version" ] || fail "-version printed '$got', want 'Version: $version'"
got=$(echo '{a:1}' | "$exe" -s -c 'values a+1' - | tr -d '\r')
[ "$got" = 2 ] || fail "query printed '$got', want 2"

case $platform in
linux-*)
    file "$exe"
    file "$exe" | grep -Eq 'statically linked|static-pie linked' || fail "not statically linked"
    ;;
darwin-*)
    otool -L "$exe"
    bad=$(otool -L "$exe" | tail -n +2 | awk '{print $1}' | grep -Ev '^/(usr/lib|System/Library)/' || true)
    [ -z "$bad" ] || fail "links non-system libraries: $bad"
    # Apple's linker signs arm64 output ad hoc (arm64 macOS runs nothing
    # unsigned) but not x86_64 output, so an unsigned amd64 build has no
    # signature to check.  release/sign-macos.sh checks the real ones.
    if [ "$platform" = darwin-arm64 ]; then
        codesign --verify --verbose "$exe" || fail "no valid (ad hoc) signature"
    fi
    ;;
windows-*)
    if command -v llvm-readobj > /dev/null; then
        dlls=$(llvm-readobj --coff-imports "$exe" | sed -n 's/^ *Name: *//p' | sort -u)
        echo "$dlls"
        bad=$(echo "$dlls" | grep -Ei '^(vcruntime|msvcp|ucrtbase|api-ms-win-crt)' || true)
        [ -z "$bad" ] || fail "imports C runtime DLLs: $bad"
    else
        echo "llvm-readobj not found: not checking the imported DLLs"
    fi
    ;;
*) fail "unknown platform" ;;
esac
echo "check-binary: $platform: ok"
