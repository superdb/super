#!/bin/bash
# Builds and tests every crate but xtask on Windows.  xtask, the ztest runner,
# runs the ztests' shell scripts and is Unix-only (the superdb-sio tests that
# read ztests through it are left out on Windows too).  Tests that send Unix
# signals, make symlinks or use fifos are compiled only on Unix (each says
# why).  Tests still failing on Windows are skipped here by name, each with
# its reason, in windows-test-skips.txt.
set -euo pipefail
skips=()
while read -r name _; do
  skips+=(--skip "$name")
done < <(grep -v '^#' .github/windows-test-skips.txt | grep .)
cargo run --quiet -p testrun -- --workspace --exclude xtask -- "${skips[@]}"
