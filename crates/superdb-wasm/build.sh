#!/bin/sh
#
# Builds SuperDB's engine for browsers (crates/superdb-wasm) into OUT
# (default: target/superdb-wasm/pkg): superdb_wasm_bg.wasm and its
# JavaScript glue, superdb_wasm.js, an ES module (wasm-bindgen's web
# target).
#
# Needs Rust's wasm32-unknown-unknown target (rustup target add
# wasm32-unknown-unknown) and wasm-bindgen-cli of the version the crate
# uses (cargo install wasm-bindgen-cli --version VERSION, which this
# script names if it's missing).  With binaryen's wasm-opt in PATH (or in
# WASM_OPT), it also optimizes the module for size.  No C compiler and no
# Go toolchain are needed.
#
#   SUPER_VERSION   the version the engine reports (default: git describe)

set -eu
crate=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$crate/../.." && pwd)
out=${1:-$root/target/superdb-wasm/pkg}
mkdir -p "$out"
out=$(cd "$out" && pwd)

want=$(sed -n 's/^wasm-bindgen = "=\(.*\)"$/\1/p' "$crate/Cargo.toml")
have=$(wasm-bindgen --version 2>/dev/null | awk '{print $2}') || true
if [ "$have" != "$want" ]; then
  echo "superdb-wasm: needs wasm-bindgen-cli $want (have ${have:-none}):" >&2
  echo "  cargo install wasm-bindgen-cli --version $want --locked" >&2
  exit 1
fi

SUPER_VERSION=${SUPER_VERSION:-$(git -C "$root" describe --tags --always --dirty 2>/dev/null || echo unknown)}
export SUPER_VERSION
# Every operator runs on the one thread, so it gets the stack that the
# native runtime spreads over its threads: 8 MiB, not the target's 1 MiB,
# for deeply nested values.
CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS="${CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS:-} -C link-arg=-zstack-size=8388608"
export CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS
cargo build --release --target wasm32-unknown-unknown \
  --manifest-path "$crate/Cargo.toml" --target-dir "$root/target"
wasm-bindgen --target web --out-dir "$out" \
  "$root/target/wasm32-unknown-unknown/release/superdb_wasm.wasm"

# The glue keeps one instance of the module in variables of its own, so
# it's wrapped in a function (makeGlue) that makes a glue for each
# instance, and js/restart.js, which restarts the module when a call ends
# it, exports the same API over it.  It's still one file.
glue="$out/superdb_wasm.js"
sed -e '/^\/\* @ts-self-types=/d' \
  -e 's/^export function /function /' \
  -e '/^export { initSync, __wbg_init as default };$/d' "$glue" > "$glue.body"
if grep -q '^ *export ' "$glue.body"; then
  echo "superdb-wasm: wasm-bindgen's glue exports something build.sh doesn't wrap" >&2
  exit 1
fi
{
  echo '/* @ts-self-types="./superdb_wasm.d.ts" */'
  echo
  echo '// wasm-bindgen'"'"'s glue for one instance of the module.'
  echo '// e is its engine (see restart.js), which sees the calls of its imports.'
  echo 'function makeGlue(e) {'
  cat "$glue.body"
  echo 'const __wbg_get_imports_unwrapped = __wbg_get_imports;'
  echo '__wbg_get_imports = () => wrapImports(e, __wbg_get_imports_unwrapped());'
  echo 'return { parse, run, setInputs, start, version, allocFailed, initSync, init: __wbg_init,'
  echo '    module: () => wasmModule, exports: () => wasm };'
  echo '}'
  cat "$crate/js/restart.js"
} > "$glue"
rm "$glue.body"
# allocFailed is restart.js's, not the API's.
perl -0 -i -pe 's{/\*\*(?:(?!\*/).)*?\*/\nexport function allocFailed\(\): number;\n\n?}{}s' "$out/superdb_wasm.d.ts"
if grep -q '^export function allocFailed' "$out/superdb_wasm.d.ts"; then
  echo "superdb-wasm: couldn't take allocFailed out of superdb_wasm.d.ts" >&2
  exit 1
fi

wasm_opt=${WASM_OPT:-$(command -v wasm-opt || true)}
if [ -n "$wasm_opt" ]; then
  # wasm-bindgen's output uses these features, which wasm-opt must allow.
  "$wasm_opt" -Oz --enable-bulk-memory --enable-nontrapping-float-to-int \
    --enable-sign-ext --enable-mutable-globals --enable-reference-types \
    --enable-multivalue \
    -o "$out/superdb_wasm_bg.wasm" "$out/superdb_wasm_bg.wasm"
else
  echo "superdb-wasm: no wasm-opt (binaryen), so the module isn't optimized for size" >&2
fi
ls -l "$out/superdb_wasm_bg.wasm" | awk '{printf "superdb_wasm_bg.wasm: %.1f MB\n", $5 / 1048576}'
