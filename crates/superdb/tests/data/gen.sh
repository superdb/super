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

# Floats whose zone-map bounds depend on where NaN and the zeros sort:
# one field per case, each with values in an order that tells a writer
# that orders NaN first, or prefers -0 or 0, from one that keeps the
# first of equal values as super does.  The last three records have
# other types, so each of their fields has columns of more than one
# numeric type (float32 and float64, or int64 and float64), with NaN,
# whose bounds the zone map merges.
cat > nans.sup <<'END'
{nan_mid:1.,all_nan:NaN,zeros:0.,neg_first:-0.,nan_first:NaN,f32:1.::float32}
{nan_mid:NaN,all_nan:NaN,zeros:-0.,neg_first:0.,nan_first:3.,f32:NaN::float32}
{nan_mid:-2.,all_nan:NaN,zeros:2.,neg_first:-1.,nan_first:-Inf,f32:-0.::float32}
{mix_a:1.::float32,mix_b:NaN,int_nan:5}
{mix_a:NaN,mix_b:1.::float32,int_nan:NaN}
{mix_a:2.,mix_b:2.::float32,int_nan:-1}
END
run "$SUPER" -f bsup -o nans.cols.bsup nans.sup
rm -f nans.sup

# Networks, IPv4 and IPv6, in two record types, so a path has two columns
# whose bounds the zone map merges: super orders networks by address
# family (IPv4 first), then prefix length, then address.
cat > nets.sup <<'END'
{id:1,n:10.0.0.0/8}
{id:2,n:::/0,x:1}
{id:3,n:2001:db8::/32,x:1}
{id:4,n:255.0.0.0/8}
{id:5,n:::1/128,x:1}
{id:6,n:192.168.0.0/16}
{id:7,n:10.0.0.0/16}
END
run "$SUPER" -f bsup -o nets.cols.bsup nets.sup
rm -f nets.sup

python3 -c 'for i in range(5000): print("{b:%s,n:%d}" % ("true" if i % 3 == 0 else "false", i % 5))' > bools.sup
run "$SUPER" -f bsup -o bools.cols.bsup bools.sup
rm -f bools.sup

run "$SUPER" -f bsup -o typevals.cols.bsup typevals.sup
run "$SUPER" -f bsup -rows -o typevals.rows.bsup typevals.sup
run "$SUPER" -s -o typevals.expected.sup typevals.sup

run "$SUPER" -i json -f bsup -o fused.cols.bsup fused.json
run "$SUPER" -i json -f bsup -rows -o fused.rows.bsup fused.json
run "$SUPER" -i json -s -o fused.expected.sup fused.json

run "$SUPER" -f bsup -o refs.cols.bsup refs.sup
run "$SUPER" -f bsup -rows -o refs.rows.bsup refs.sup
run "$SUPER" -s -o refs.expected.sup refs.sup

rec='type list={next:list|null} values <list>, <list>, {next:null}::list, {next:{next:null}::list}::list'
run "$SUPER" -s -o rec.expected.sup -c "$rec"
# The BSUP files are made from the SUP file, not from the query.  The order
# of a column frame's root vectors (here, type values and list values) may
# vary, and from the query super's does from run to run, which would break
# the byte-for-byte comparison in tests/interop.rs (see "BSUP root vector
# order" in port/DIVERGENCES.md).
run "$SUPER" -f bsup -o rec.cols.bsup rec.expected.sup
run "$SUPER" -f bsup -rows -o rec.rows.bsup rec.expected.sup

if [ $failed -ne 0 ]; then
  echo "super couldn't make some of the test data" >&2
  exit 1
fi
