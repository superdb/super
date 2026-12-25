//! The count aggregate function (Go's `runtime/expr/agg/count.go`).

use superdb_vector::types::{OPTION_SOME_TAG, Type};
use superdb_vector::{Any, Int, Kind, under_option, unwrap_view};

use super::{AggFunc, extend};
use crate::context::Context;
use crate::error::{Error, Result};

/// Counts the values of each group other than nulls and nones (Go's
/// `count`).
#[derive(Default)]
pub struct Count {
    counts: Vec<i64>,
}

impl AggFunc for Count {
    fn resize(&mut self, n: u32) {
        extend(&mut self.counts, n);
    }

    fn consume(&mut self, groups: &[u32], vec: &Any) {
        match vec.kind() {
            Kind::Null | Kind::None => return,
            Kind::Option => {
                let opt = under_option(vec);
                match &opt.any {
                    Any::None(_) => return,
                    Any::Dynamic(some) => {
                        for (i, &g) in groups.iter().enumerate() {
                            if some.tags[i] == OPTION_SOME_TAG {
                                self.counts[g as usize] += 1;
                            }
                        }
                        return;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        for &g in groups {
            self.counts[g as usize] += 1;
        }
    }

    fn consume_as_partial(&mut self, groups: &[u32], partial: &Any) -> Result<()> {
        let (vec, index) = unwrap_view(partial);
        let Any::Int(ints) = vec else {
            return Err(Error::new("count: bad partial"));
        };
        if partial.typ() != Type::INT64 {
            return Err(Error::new("count: bad partial"));
        }
        for (i, &g) in groups.iter().enumerate() {
            let i = index.map_or(i, |index| index[i] as usize);
            self.counts[g as usize] += ints.values[i];
        }
        Ok(())
    }

    fn result(&mut self, _: &Context) -> Any {
        Int::new(Type::INT64, self.counts.clone()).into()
    }

    fn result_as_partial(&mut self, rctx: &Context) -> Any {
        self.result(rctx)
    }

    fn consume_all(&mut self, g: u32, vec: &Any) -> bool {
        match vec.kind() {
            Kind::Null | Kind::None => {}
            Kind::Option => self.counts[g as usize] += i64::from(under_option(vec).some_len()),
            _ => self.counts[g as usize] += i64::from(vec.len()),
        }
        true
    }
}
