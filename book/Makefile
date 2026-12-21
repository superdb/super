# Builds the book's playground: the query engine, SuperDB's Rust engine
# compiled to WebAssembly (src/super.wasm, from crates/superdb-wasm, with
# its JavaScript glue in super-example/pkg), and the playground's script,
# bundled with esbuild (super-example.bundle.js).  It needs Rust with the
# wasm32-unknown-unknown target and wasm-bindgen-cli (see
# ../crates/superdb-wasm/build.sh), and npm, but no Go.

js_bundle := super-example.bundle.js
pkg := super-example/pkg

all: $(js_bundle) src/super.wasm

# The engine is rebuilt every time: cargo knows when it's up to date.
.PHONY: wasm
wasm:
	../crates/superdb-wasm/build.sh $(pkg)

src/super.wasm: wasm
	cp $(pkg)/superdb_wasm_bg.wasm $@

$(js_bundle): node_modules wasm super-example/*.js
	./node_modules/.bin/esbuild --bundle --outfile=$@ super-example/super-example.js

node_modules:
	npm install --no-save

.PHONY: codespell
codespell:
	git ls-files -c -o --exclude-standard | xargs codespell -S src/tutorials/prs.json -L nmae
