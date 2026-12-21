`ast.bsup` is the AST of the query in `ast.spq`, written by the pinned
super (port/SUPER_PIN, b57661b49) with

    super compile -f bsup -I ast.spq > ast.bsup

`tests/ast_fixture.rs` checks that the Rust AST reads it and writes it
back byte for byte.  Regenerate it when the pin moves and the AST changes.
