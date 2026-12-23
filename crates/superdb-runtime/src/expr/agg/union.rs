//! The union aggregate function (Go's `runtime/expr/agg/union.go` and
//! `runtime/sam/expr/agg/union.go`).

use std::collections::{HashMap, HashSet};

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{Any, Kind};

use super::{AggFunc, TypedBytes, build_values, expand_container};
use crate::context::Context;
use crate::error::Result;

/// Go's `agg.MaxValueSize`: the most bytes of values a group's set holds.
#[cfg(not(test))]
const MAX_VALUE_SIZE: usize = 1024 * 1024 * 1024;
/// A small limit for testing.
#[cfg(test)]
const MAX_VALUE_SIZE: usize = 64;

/// The message of the result of a group whose set exceeds
/// [`MAX_VALUE_SIZE`].
const TOO_BIG: &str = "union: set of values larger than 1 GiB";

/// The set of the distinct values of each group (Go's `union`).
#[derive(Default)]
pub struct UnionAgg {
    unions: Vec<Union>,
}

/// One group's set (Go's sam `Union`).
#[derive(Default)]
struct Union {
    /// The types in order of arrival and the bodies of each.
    order: Vec<Type>,
    types: HashMap<Type, HashSet<Vec<u8>>>,
    size: usize,
    /// Whether the set's values exceeded [`MAX_VALUE_SIZE`], which makes
    /// the result an error.  (Go instead discards values of its map's
    /// random iteration order to stay under the limit.)  As the set's
    /// size depends only on its distinct values, whether it exceeds the
    /// limit doesn't depend on their order or on how partial results
    /// split them.
    too_big: bool,
}

impl Union {
    /// Go's `Update`.
    fn update(&mut self, typ: &Type, b: &[u8]) {
        if self.too_big {
            return;
        }
        let m = match self.types.get_mut(typ) {
            Some(m) => m,
            None => {
                self.order.push(typ.clone());
                self.types.entry(typ.clone()).or_default()
            }
        };
        if m.insert(b.to_vec()) {
            self.size += b.len();
            if self.size > MAX_VALUE_SIZE {
                self.set_too_big();
            }
        }
    }

    /// Marks the set as too big and frees its values.
    fn set_too_big(&mut self) {
        self.too_big = true;
        self.order = Vec::new();
        self.types = HashMap::new();
        self.size = 0;
    }

    /// Go's `Result`: a set of the values, of the union of their types if
    /// there are several.
    fn result(&self, rctx: &Context) -> TypedBytes {
        if self.too_big {
            return error(rctx, TOO_BIG);
        }
        if self.order.is_empty() {
            return TypedBytes {
                typ: Type::NULL,
                body: Vec::new(),
            };
        }
        let sctx = &rctx.sctx;
        let mut b = Builder::new();
        let inner = if self.order.len() > 1 {
            let Some(union) = sctx.lookup_type_union(&self.order) else {
                return error(rctx, "union: values of incompatible types");
            };
            for typ in &self.order {
                let tag = union.union_tag(typ).unwrap_or(0);
                for v in &self.types[typ] {
                    scode::begin_union(&mut b, tag);
                    b.append(v);
                    b.end_container();
                }
            }
            union
        } else {
            let typ = &self.order[0];
            for v in &self.types[typ] {
                b.append(v);
            }
            typ.clone()
        };
        TypedBytes {
            typ: sctx.lookup_type_set(&inner),
            body: scode::normalize_set(b.bytes()),
        }
    }
}

fn error(rctx: &Context, msg: &str) -> TypedBytes {
    TypedBytes {
        typ: rctx.sctx.lookup_type_error(&Type::STRING),
        body: msg.as_bytes().to_vec(),
    }
}

impl AggFunc for UnionAgg {
    fn resize(&mut self, n: u32) {
        while (self.unions.len() as u32) < n {
            self.unions.push(Union::default());
        }
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        if matches!(vec, Any::Dynamic(_)) || vec.kind() == Kind::None {
            return;
        }
        let typ = vec.typ();
        let mut b = Builder::new();
        for (slot, &g) in groups.iter().enumerate() {
            let v = TypedBytes::at(&mut b, vec, slot as u32);
            self.unions[g as usize].update(&typ, &v.body);
        }
    }

    fn consume_as_partial(&mut self, groups: &[u32], partial: &Any) -> Result<()> {
        if partial.kind() == Kind::Null {
            return Ok(());
        }
        if partial.kind() == Kind::Error {
            // A partial set that was too big.
            for &g in groups {
                self.unions[g as usize].set_too_big();
            }
            return Ok(());
        }
        let (elem_groups, values) = expand_container(groups, partial)?;
        let typ = values.typ();
        let mut b = Builder::new();
        for (slot, &g) in elem_groups.iter().enumerate() {
            let v = TypedBytes::at(&mut b, &values, slot as u32);
            let (typ, body) = match view(&typ) {
                TypeView::Union(types) => {
                    let (tag, body) = scode::untag(&v.body);
                    match types.get(tag) {
                        Some(t) => (t.clone(), body.to_vec()),
                        None => continue,
                    }
                }
                _ => (typ.clone(), v.body),
            };
            self.unions[g as usize].update(&typ, &body);
        }
        Ok(())
    }

    fn result(&mut self, rctx: &Context) -> Any {
        let vals: Vec<TypedBytes> = self.unions.iter().map(|u| u.result(rctx)).collect();
        build_values(rctx, &vals)
    }

    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        self.result(rctx)
    }
}

#[cfg(test)]
mod tests {
    use superdb_vector::{Int, to_values};

    use super::*;

    fn result(u: &mut UnionAgg, rctx: &Context) -> Vec<String> {
        let mut f = superdb::sup::Formatter::new();
        let vals = to_values(&u.result(rctx)).unwrap();
        vals.iter().map(|v| f.format(v)).collect()
    }

    #[test]
    fn too_big() {
        let rctx = Context::new(superdb::Context::new());
        // Each int64 body here is 8 bytes, so 9 distinct values exceed
        // the test limit of 64 bytes, in any order and however they're
        // split into partials.
        let vals: Vec<i64> = (0..9).map(|i| i64::MAX - i).collect();
        let want = vec![format!("error(\"{TOO_BIG}\")"), "set[1]".to_string()];
        for split in 0..vals.len() {
            let mut whole = UnionAgg::default();
            whole.resize(2);
            let mut rev = vals.clone();
            rev.rotate_left(split);
            let groups = vec![0; vals.len()];
            whole.consume(&groups, &Int::new(Type::INT64, rev.clone()).into());
            whole.consume(&[1], &Int::new(Type::INT64, vec![1]).into());
            assert_eq!(result(&mut whole, &rctx), want);

            // Two partials, combined.
            let (a, b) = rev.split_at(split);
            let mut combined = UnionAgg::default();
            combined.resize(2);
            for part in [a, b] {
                let mut p = UnionAgg::default();
                p.resize(2);
                p.consume(
                    &vec![0; part.len()],
                    &Int::new(Type::INT64, part.to_vec()).into(),
                );
                p.consume(&[1], &Int::new(Type::INT64, vec![1]).into());
                let partial = p.result_as_partial(&rctx);
                consume_partial(&mut combined, &partial);
            }
            assert_eq!(result(&mut combined, &rctx), want, "split at {split}");
        }
    }

    /// Consumes a partial result of groups 0 and 1, one group at a time.
    fn consume_partial(u: &mut UnionAgg, partial: &Any) {
        for g in 0..2u32 {
            let one = superdb_vector::pick(partial, &[g]);
            superdb_vector::apply(
                superdb_vector::APPLY_RIP_UNIONS,
                &mut |vecs: &[Any]| {
                    u.consume_as_partial(&[g], &vecs[0]).unwrap();
                    Some(superdb_vector::Null::new(vecs[0].len()).into())
                },
                vec![one],
            );
        }
    }
}
