//! Reading and writing ASTs as super-structured values.
//!
//! Go: `compiler/ast/unpack.go`.  Go's `unpack` package reads a JSON AST
//! into the Go type named by each node's `kind` field.  Here serde's
//! internally tagged enums do that (see [`crate::ast`]).

use super::{Marshal, Seq};

/// Reads an AST from a super-structured value: an array of operators, as
/// `super compile -f bsup` writes it.
pub fn unmarshal(v: &superdb::Value) -> superdb::Result<Seq> {
    superdb::from_value(v)
}

/// Writes an AST as the super-structured value that Go's `super.Marshal`
/// writes for the same Go AST.
pub fn marshal(seq: &Seq) -> superdb::Value {
    seq.marshal()
}

#[cfg(test)]
mod tests {
    use super::{marshal, unmarshal};
    use crate::ast::{Loc, PassOp, Seq};
    use superdb::Value;

    fn pass() -> Value {
        let seq: Seq = vec![
            PassOp {
                loc: Loc::new(1, 2),
            }
            .into(),
        ];
        marshal(&seq)
    }

    /// Calls `f` on the record of the `PassOp` in `v` (leaving the array's
    /// element type as it was, which `unmarshal` doesn't look at).
    fn edit(v: &mut Value, f: impl FnOnce(&mut Vec<(String, Value)>)) {
        let Value::Array(_, ops) = v else {
            panic!("{v}")
        };
        let Value::Record(fields) = &mut ops[0] else {
            panic!("{v}")
        };
        f(fields);
    }

    #[test]
    fn reads_written_ast() {
        let v = pass();
        assert_eq!(marshal(&unmarshal(&v).unwrap()), v);
    }

    #[test]
    fn rejects_unknown_field() {
        let mut v = pass();
        edit(&mut v, |r| r.push(("extra".into(), Value::Bool(true))));
        let err = unmarshal(&v).unwrap_err().to_string();
        assert!(err.contains("extra"), "{err}");
    }

    #[test]
    fn rejects_unknown_kind() {
        let mut v = pass();
        edit(&mut v, |r| r[0].1 = Value::String("NoSuchOp".into()));
        assert!(unmarshal(&v).is_err());
    }
}
