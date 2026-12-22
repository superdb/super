//! Reads a DAG written by `super compile -dag -f bsup` on stdin and writes
//! it back as BSUP from the Rust DAG types, e.g.,
//! `super compile -dag -f bsup 'values 1' | cargo run -p superdb-dag --example dagcat | super -s -`.

use std::io::{Read, Write};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input)?;
    let dag = superdb_dag::Main::from_bsup(&input)?;
    std::io::stdout().write_all(&dag.to_bsup()?)?;
    Ok(())
}
