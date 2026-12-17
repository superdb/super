//! Merging the vectors of a dynamic that have the same type (Go's
//! `vector/vbuild/merge.go`), which is in `superdb_vector` since the BSUP
//! loader uses it too.

pub use superdb_vector::{merge, merge_same_types};

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use superdb_vector::scode::Builder;
    use superdb_vector::types::Context;
    use superdb_vector::{Any, Dynamic, value_at};

    /// A vector of the SUP values `vals`.
    pub(crate) fn vec_of(sctx: &Context, vals: &[&str]) -> Any {
        let vals: Vec<superdb::Value> = vals
            .iter()
            .map(|v| superdb::sup::parse_value(sctx, v).unwrap())
            .collect();
        superdb_vector::from_values(sctx, &vals).unwrap()
    }

    /// The SUP text of the values of `vec`.
    pub(crate) fn sups(vec: &Any) -> Vec<String> {
        (0..vec.len())
            .map(|i| superdb::sup::format_value(&superdb_vector::to_value(vec, i).unwrap()))
            .collect()
    }

    /// The SUP text of the types of the values of `vec`.
    pub(crate) fn types(vec: &Any) -> Vec<String> {
        let mut b = Builder::new();
        (0..vec.len())
            .map(|i| value_at(&mut b, vec, i).0.to_string())
            .collect()
    }

    #[test]
    fn merges_same_types() {
        let sctx = Context::new();
        let a = vec_of(&sctx, &["1", "2"]);
        let b = vec_of(&sctx, &["\"x\""]);
        let c = vec_of(&sctx, &["3"]);
        let d: Any = Dynamic::new(vec![0, 1, 2, 0], vec![a, b, c]).into();
        let out = merge_same_types(&sctx, &d);
        let Any::Dynamic(od) = &out else {
            panic!("not a dynamic")
        };
        assert_eq!(od.values.len(), 2);
        assert_eq!(sups(&out), ["1", "\"x\"", "3", "2"]);
        // All of one type.
        let a = vec_of(&sctx, &["1", "2"]);
        let c = vec_of(&sctx, &["3"]);
        let d: Any = Dynamic::new(vec![1, 0, 0], vec![a, c]).into();
        let out = merge_same_types(&sctx, &d);
        assert!(!matches!(out, Any::Dynamic(_)));
        assert_eq!(sups(&out), ["3", "1", "2"]);
    }

    #[test]
    fn distinct_types_unchanged() {
        let sctx = Context::new();
        let a = vec_of(&sctx, &["1"]);
        let b = vec_of(&sctx, &["\"x\""]);
        let d: Any = Dynamic::new(vec![1, 0], vec![a, b]).into();
        let out = merge_same_types(&sctx, &d);
        assert!(matches!(out, Any::Dynamic(_)));
        assert_eq!(sups(&out), ["\"x\"", "1"]);
    }
}
