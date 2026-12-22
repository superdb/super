//! The collect_map aggregate function (Go's
//! `runtime/expr/agg/collectmap.go` and
//! `runtime/sam/expr/agg/collectmap.go`).

use std::collections::HashMap;
use std::sync::Arc;

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{Any, Kind};

use super::{AggFunc, TypedBytes, build_values};
use crate::context::Context;
use crate::error::Result;

/// Merges the maps of each group into one map (Go's `collectMap`).
pub struct CollectMap {
    rctx: Arc<Context>,
    maps: Vec<MapState>,
}

impl CollectMap {
    /// Go's `newCollectMap`.
    pub fn new(rctx: &Arc<Context>) -> CollectMap {
        CollectMap {
            rctx: rctx.clone(),
            maps: Vec::new(),
        }
    }
}

/// One group's map (Go's sam `CollectMap`): entries keyed by the key's
/// type value and tagged body.  A later entry with the same key replaces
/// an earlier one.
#[derive(Default)]
struct MapState {
    entries: HashMap<Vec<u8>, (TypedBytes, TypedBytes)>,
}

impl MapState {
    /// Go's `Consume`.
    fn consume(&mut self, rctx: &Context, val: &TypedBytes) {
        if val.typ == Type::NULL {
            return;
        }
        let TypeView::Map(ktyp, vtyp) = view(val.typ.under()) else {
            return;
        };
        let mut it = scode::Iter::new(&val.body);
        while !it.done() {
            let key_tag_and_body = it.next_tag_and_body();
            let key = TypedBytes {
                typ: ktyp.clone(),
                body: scode::body(key_tag_and_body).to_vec(),
            }
            .deunion_into_nameds();
            if it.done() {
                break;
            }
            let v = TypedBytes {
                typ: vtyp.clone(),
                body: it.next_body().to_vec(),
            }
            .deunion_into_nameds();
            let Ok(mut id) = rctx.sctx.lookup_type_value(&key.typ) else {
                continue;
            };
            id.extend_from_slice(key_tag_and_body);
            // This squashes an existing value, which is what we want.
            self.entries.insert(id, (key, v));
        }
    }

    /// Go's `Result`.
    fn result(&self, rctx: &Context) -> TypedBytes {
        if self.entries.is_empty() {
            return TypedBytes {
                typ: Type::NULL,
                body: Vec::new(),
            };
        }
        let sctx = &rctx.sctx;
        let ktypes: Vec<Type> = self.entries.values().map(|(k, _)| k.typ.clone()).collect();
        let vtypes: Vec<Type> = self.entries.values().map(|(_, v)| v.typ.clone()).collect();
        let (Ok(ktyp), Ok(vtyp)) = (sctx.unique_union(ktypes), sctx.unique_union(vtypes)) else {
            return TypedBytes {
                typ: sctx.lookup_type_error(&Type::STRING),
                body: b"collect_map: bad types".to_vec(),
            };
        };
        let mut b = Builder::new();
        for (k, v) in self.entries.values() {
            append_map_val(&mut b, &ktyp, k);
            append_map_val(&mut b, &vtyp, v);
        }
        TypedBytes {
            typ: sctx.lookup_type_map(&ktyp, &vtyp),
            body: scode::normalize_map(b.bytes()),
        }
    }
}

/// Go's `appendMapVal`: appends `val` as a value of `typ`, tagging it if
/// `typ` is the union of several types.
fn append_map_val(b: &mut Builder, typ: &Type, val: &TypedBytes) {
    if *typ != val.typ
        && let TypeView::Union(_) = view(typ)
    {
        let val = val.deunion();
        let tag = typ.union_tag(&val.typ).unwrap_or(0);
        scode::begin_union(b, tag);
        b.append(&val.body);
        b.end_container();
        return;
    }
    b.append(&val.body);
}

impl AggFunc for CollectMap {
    /// A later entry replaces an earlier one with the same key.
    fn order_sensitive(&self) -> bool {
        true
    }

    fn resize(&mut self, n: u32) {
        while (self.maps.len() as u32) < n {
            self.maps.push(MapState::default());
        }
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        if matches!(vec, Any::Dynamic(_))
            || matches!(vec.kind(), Kind::Null | Kind::Error | Kind::Missing)
        {
            return;
        }
        let mut b = Builder::new();
        for (slot, &g) in groups.iter().enumerate() {
            let val = TypedBytes::at(&mut b, vec, slot as u32);
            self.maps[g as usize].consume(&self.rctx, &val);
        }
    }

    fn consume_as_partial(&mut self, groups: &[u32], partial: &Any) -> Result<()> {
        self.consume(groups, partial);
        Ok(())
    }

    fn result(&mut self, rctx: &Context) -> Any {
        let vals: Vec<TypedBytes> = self.maps.iter().map(|m| m.result(rctx)).collect();
        build_values(rctx, &vals)
    }

    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        self.result(rctx)
    }
}
