//! The and and or aggregate functions (Go's
//! `runtime/expr/agg/logical.go`).

use superdb_vector::bitvec::Bits;
use superdb_vector::types::Primitive;
use superdb_vector::{Any, Bool, Kind, Null, combine, reverse_pick, under};

use super::{AggFunc, extend};
use crate::context::Context;
use crate::error::{Error, Result};
use crate::expr::logic::flatten_bool;

/// Computes "and" or "or" of the Booleans of each group (Go's `logical`).
pub struct Logical {
    is_and: bool,
    vals: Bits,
    /// Whether a group has seen a value.
    has: Vec<bool>,
}

impl Logical {
    /// Go's `newAnd` (`is_and`) and `newOr`.
    pub fn new(is_and: bool) -> Logical {
        Logical {
            is_and,
            vals: Bits::new_false(0),
            has: Vec::new(),
        }
    }
}

impl AggFunc for Logical {
    fn resize(&mut self, n: u32) {
        self.vals.resize(n);
        extend(&mut self.has, n);
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        if matches!(vec, Any::Dynamic(_)) || vec.typ().id() != Primitive::Bool.id() {
            return;
        }
        let bools = flatten_bool(under(vec));
        for (i, &g) in groups.iter().enumerate() {
            let b = bools.bits.is_set(i as u32);
            if !self.has[g as usize] {
                self.has[g as usize] = true;
                self.vals.set_to(g, b);
            } else if self.is_and {
                let v = self.vals.is_set_direct(g) && b;
                self.vals.set_to(g, v);
            } else {
                let v = self.vals.is_set_direct(g) || b;
                self.vals.set_to(g, v);
            }
        }
    }

    fn consume_as_partial(&mut self, groups: &[u32], partial: &Any) -> Result<()> {
        if !matches!(partial.kind(), Kind::Bool | Kind::Null) {
            return Err(Error::new("and/or: bad partial"));
        }
        self.consume(groups, partial);
        Ok(())
    }

    fn result(&mut self, _: &Context) -> Any {
        let nulls: Vec<u32> = (0..self.has.len() as u32)
            .filter(|&g| !self.has[g as usize])
            .collect();
        let bools: Any = Bool::new(self.vals.clone()).into();
        if nulls.is_empty() {
            return bools;
        }
        let null: Any = Null::new(nulls.len() as u32).into();
        if nulls.len() == self.has.len() {
            return null;
        }
        combine(&reverse_pick(&bools, &nulls), &nulls, null)
    }

    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        self.result(rctx)
    }
}
