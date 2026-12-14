//! The distinct modifier of aggregate functions (Go's
//! `runtime/expr/agg/distinct.go`).

use std::collections::HashMap;
use std::sync::Arc;

use superdb_vector::scode::Builder;
use superdb_vector::types::Type;
use superdb_vector::{Any, Kind, Uint, deunion, under_option};

use super::{AggFunc, BoxAgg, TypedBytes, build_arrays, expand_container, pick_slice};
use crate::context::Context;
use crate::error::Result;
use crate::vhash::Table;

/// Feeds the distinct values of each group to a function (Go's
/// `distinct`).  The distinct (group, value) pairs are kept in a hash
/// table per value type.
pub struct Distinct {
    rctx: Arc<Context>,
    fun: BoxAgg,
    n: u32,
    tables: Vec<Table>,
    index: HashMap<Type, usize>,
}

impl Distinct {
    /// Go's `newDistinct`.
    pub fn new(rctx: &Arc<Context>, fun: BoxAgg) -> Distinct {
        Distinct {
            rctx: rctx.clone(),
            fun,
            n: 0,
            tables: Vec::new(),
            index: HashMap::new(),
        }
    }

    fn consume_here(&mut self, groups: &[u32], vec: &Any) {
        let mut vec = vec.clone();
        if vec.kind() == Kind::Option {
            // An option is the same value as its payload, as == compares
            // them (and as group keys are), so some(1) and 1 are one
            // distinct value.  Its somes and none are split below.
            vec = under_option(&vec).any.clone();
        }
        if let Any::Union(u) = &vec {
            // Values of an anonymous union are compared by their
            // elemental values (e.g., 1::(int64|string) is the same as 1)
            // since collect flattens them anyway.  Named unions are kept
            // intact.
            vec = Any::Dynamic(u.dynamic().clone());
        }
        if let Any::Dynamic(d) = &vec {
            for (tag, slots) in d.reverse_tag_map().iter().enumerate() {
                if !slots.is_empty() {
                    self.consume(&pick_slice(groups, slots), &d.values[tag]);
                }
            }
            return;
        }
        self.insert(groups, &vec);
    }

    fn insert(&mut self, groups: &[u32], vec: &Any) {
        if vec.is_empty() {
            return;
        }
        let typ = vec.typ();
        let k = match self.index.get(&typ) {
            Some(&k) => k,
            None => {
                self.tables
                    .push(Table::new(vec![Type::UINT32, typ.clone()]));
                self.index.insert(typ, self.tables.len() - 1);
                self.tables.len() - 1
            }
        };
        // The key types match by construction.
        let _ = self.tables[k].find_or_insert(&[groups_vector(groups), vec.clone()]);
    }

    /// Go's `each`: the groups and values of each table's distinct pairs.
    fn each(&self) -> Vec<(Vec<u32>, Any)> {
        let sctx = &self.rctx.sctx;
        self.tables
            .iter()
            .map(|table| {
                let keys = table.keys(sctx);
                let groups = match &keys[0] {
                    Any::Uint(u) => u.values.iter().map(|&g| g as u32).collect(),
                    _ => Vec::new(),
                };
                (groups, keys[1].clone())
            })
            .collect()
    }
}

/// Go's `groupsVector`.
fn groups_vector(groups: &[u32]) -> Any {
    let vals = groups.iter().map(|&g| u64::from(g)).collect();
    Uint::new(Type::UINT32, vals).into()
}

impl AggFunc for Distinct {
    /// Whether the wrapped function wants union values intact.
    fn no_rip(&self) -> bool {
        self.fun.no_rip()
    }

    fn resize(&mut self, n: u32) {
        self.n = n;
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        superdb_vector::stack::grow(|| self.consume_here(groups, vec))
    }

    fn consume_as_partial(&mut self, groups: &[u32], partial: &Any) -> Result<()> {
        if partial.kind() == Kind::Null {
            return Ok(());
        }
        let (elem_groups, values) = expand_container(groups, partial)?;
        self.consume(&elem_groups, &deunion(&values));
        Ok(())
    }

    fn result(&mut self, rctx: &Context) -> Any {
        self.fun.resize(self.n);
        for (groups, vals) in self.each() {
            self.fun.consume(&groups, &vals);
        }
        self.fun.result(rctx)
    }

    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        let mut groups = Vec::new();
        let mut vals = Vec::new();
        let mut b = Builder::new();
        for (g, vec) in self.each() {
            for slot in 0..vec.len() {
                vals.push(TypedBytes::at(&mut b, &vec, slot));
            }
            groups.extend(g);
        }
        build_arrays(rctx, self.n, &groups, &vals, true)
    }
}
