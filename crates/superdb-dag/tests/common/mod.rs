//! Helpers shared by the tests that run `super`.

use std::collections::BTreeMap;

use superdb::Value;
use superdb::bsup::Reader;
use superdb_dag::Main;

/// Returns $SUPER, or None after saying loudly that `test` is skipped.
pub fn super_cmd(test: &str) -> Option<String> {
    match std::env::var("SUPER") {
        Ok(s) if !s.is_empty() => Some(s),
        _ => {
            eprintln!();
            eprintln!("**** SKIPPING {test}: SUPER isn't set. ****");
            eprintln!("**** Set SUPER to the pinned super binary to run it. ****");
            eprintln!();
            None
        }
    }
}

/// Round-trips the DAG in Go's BSUP `go` (see the corpus test) and returns
/// the BSUP written from the Rust DAG.
pub fn round_trip(go: &[u8]) -> Result<Vec<u8>, String> {
    let mut r = Reader::new(go);
    let go_val = r
        .next_value()
        .map_err(|e| format!("superdb can't read Go's BSUP: {e}"))?
        .ok_or("no value")?;
    if r.next_value().map_err(|e| e.to_string())?.is_some() {
        return Err("more than one value".into());
    }
    let dag = Main::from_value(&go_val).map_err(|e| format!("read: {e}"))?;
    let rust_val = dag.to_value().map_err(|e| format!("marshal: {e}"))?;
    if rust_val != go_val {
        return Err(format!(
            "marshaled value differs from Go's: {}",
            first_difference(&go_val, &rust_val)
        ));
    }
    let bsup = dag.to_bsup().map_err(|e| format!("write: {e}"))?;
    let again = Main::from_bsup(&bsup).map_err(|e| format!("reread: {e}"))?;
    if again != dag {
        return Err("DAG read back from its own BSUP differs".into());
    }
    Ok(bsup)
}

/// Describes the first place where `go` and `rust` differ.
pub fn first_difference(go: &Value, rust: &Value) -> String {
    fn walk(path: &str, a: &Value, b: &Value) -> Option<String> {
        match (a, b) {
            (Value::Record(fa), Value::Record(fb)) if fa.len() == fb.len() => {
                for ((na, va), (nb, vb)) in fa.iter().zip(fb) {
                    if na != nb {
                        return Some(format!("{path}: field {na} vs {nb}"));
                    }
                    if let Some(d) = walk(&format!("{path}.{na}"), va, vb) {
                        return Some(d);
                    }
                }
                None
            }
            (Value::Array(ta, va), Value::Array(tb, vb)) if va.len() == vb.len() => {
                for (i, (x, y)) in va.iter().zip(vb).enumerate() {
                    if let Some(d) = walk(&format!("{path}[{i}]"), x, y) {
                        return Some(d);
                    }
                }
                (ta != tb).then(|| format!("{path}: element type {ta} vs {tb}"))
            }
            (Value::Union(ta, va), Value::Union(tb, vb)) => walk(path, va, vb)
                .or_else(|| (ta != tb).then(|| format!("{path}: union type {ta} vs {tb}"))),
            _ => (a != b).then(|| format!("{path}: Go {a} vs Rust {b}")),
        }
    }
    walk("", go, rust).unwrap_or_else(|| "(types differ)".into())
}

/// Counts the values of each `kind` in a DAG.
pub fn count_kinds(v: &Value, kinds: &mut BTreeMap<String, usize>) {
    match v {
        Value::Record(fields) => {
            for (n, f) in fields {
                if let (true, Value::String(k)) = (n == "kind", f) {
                    *kinds.entry(k.clone()).or_default() += 1;
                }
                count_kinds(f, kinds);
            }
        }
        Value::Array(_, vals) => vals.iter().for_each(|v| count_kinds(v, kinds)),
        Value::Union(_, v) => count_kinds(v, kinds),
        Value::Map(_, _, entries) => entries.iter().for_each(|(_, v)| count_kinds(v, kinds)),
        _ => {}
    }
}
