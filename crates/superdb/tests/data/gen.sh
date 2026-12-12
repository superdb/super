#!/bin/sh
#
# Regenerates the test data here with SuperDB's super command (see
# README.md).  VERSION records which super made it.  If super can't make a
# file, the script goes on to the next one, and at the end it exits nonzero.
#
# Usage, from any directory (e.g., from the crate directory):
#   sh tests/data/gen.sh
#   SUPER=/path/to/super sh tests/data/gen.sh

set -u
SUPER=${SUPER:-super}
cd "$(dirname "$0")"
failed=0
run() {
  "$@" || { echo "failed: $*" >&2; failed=1; }
}

run "$SUPER" -version > VERSION

run "$SUPER" -f bsup -o types.cols.bsup types.sup
run "$SUPER" -f bsup -rows -o types.rows.bsup types.sup
run "$SUPER" -s -o types.expected.sup types.sup

run python3 gen_mixed.py 600 > mixed.sup
run "$SUPER" -f bsup -o mixed.cols.bsup mixed.sup
run "$SUPER" -f bsup -rows -o mixed.rows.bsup mixed.sup
run "$SUPER" -s -o mixed.expected.sup mixed.sup
rm -f mixed.sup

run python3 gen_mixed.py 600 records > zones.sup
run "$SUPER" -f bsup -o zones.cols.bsup zones.sup
rm -f zones.sup

if [ $failed -ne 0 ]; then
  echo "super couldn't make some of the test data" >&2
  exit 1
fi
