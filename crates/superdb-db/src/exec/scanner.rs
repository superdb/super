//! The scanner of a compaction's data objects (Go's `NewObjectScanner`:
//! a lister of the objects, a slicer and a table scanner).
//!
//! Go lists the objects in the table's order, groups the objects whose key
//! ranges overlap into slices, and merges each slice's values on the
//! table's sort key, so the values come out in sort order.  This does the
//! same: it streams each object's values with the BSUP reader and merges
//! the objects of a slice k ways (each object is already sorted), taking
//! equal keys from the object that comes first in the lister's order.
//! It holds at most [`REFILL`] values of each object of a slice, plus the
//! vector being returned, so memory doesn't grow with the data.  The
//! runtime's table scan (P4-4a) will read objects as vectors; until then
//! this is value-based, which is correct but slower.

use std::collections::VecDeque;
use std::io::BufReader;
use std::sync::Arc;

use superdb::Value;
use superdb_dag::Which;
use superdb_runtime::context::Context;
use superdb_runtime::expr::sortcmp::{Comparator, SortKeys};
use superdb_runtime::vio::Puller;
use superdb_vector::{Any, from_values};

use crate::commits::{DataObject, to_objects};
use crate::data::{Object, lister_order};
use crate::error::{Error, Result};
use crate::extent::Span;
use crate::storage;
use crate::table::Table;
use crate::writer::sort_comparator;

/// The most values in a vector the scanner returns.
pub(super) const BATCH_VALUES: usize = 2048;

/// The most values of one object the merge holds at a time.
pub(super) const REFILL: usize = 256;

type ObjectReader = superdb::bsup::Reader<BufReader<Box<dyn storage::Reader>>>;

/// The values of one object of the slice being merged.
struct Source {
    /// The object's reader, until it's read to its end.
    reader: Option<ObjectReader>,
    /// The values read, of which those from `pos` on are still to return.
    vals: Vec<Value>,
    /// The sort keys of `vals`, if the table has a sort key.
    keys: Option<SortKeys>,
    pos: usize,
}

impl Source {
    fn has_value(&self) -> bool {
        self.pos < self.vals.len()
    }
}

/// A puller of the values of some of a table's data objects, in the
/// table's sort order.
pub(super) struct ObjectScanner {
    rctx: Arc<Context>,
    table: Table,
    /// The comparator of the table's sort keys, if it has any.
    cmp: Option<Comparator>,
    /// The slices still to read: groups of objects whose key ranges
    /// overlap, in the table's order.
    slices: VecDeque<Vec<Object>>,
    /// The objects of the slice being merged.
    sources: Vec<Source>,
    /// The most values held at once (for tests).
    peak: usize,
}

impl ObjectScanner {
    pub(super) fn new(rctx: &Arc<Context>, table: Table, objects: &[DataObject]) -> ObjectScanner {
        let mut objects = to_objects(objects);
        let order = table.config.sort_keys.first().map(|k| k.order);
        lister_order(&mut objects, order);
        let mut slices: VecDeque<Vec<Object>> = VecDeque::new();
        if order.is_none() {
            // Without a sort key, the objects are read one after another.
            slices.extend(objects.into_iter().map(|o| vec![o]));
        } else {
            // Whether key ranges overlap doesn't depend on the order, so
            // spans are ascending whatever the table's order.
            let mut span: Option<Span> = None;
            for o in objects {
                match &mut span {
                    Some(s) if s.overlaps_range(&o.min, &o.max) => {
                        s.extend(&o.min);
                        s.extend(&o.max);
                        slices.back_mut().expect("a slice").push(o);
                    }
                    _ => {
                        span = Some(Span::from_order(o.min.clone(), o.max.clone(), Which::Asc));
                        slices.push_back(vec![o]);
                    }
                }
            }
        }
        let cmp = (!table.config.sort_keys.is_empty())
            .then(|| sort_comparator(rctx, &table.config.sort_keys));
        ObjectScanner {
            rctx: rctx.clone(),
            table,
            cmp,
            slices,
            sources: Vec::new(),
            peak: 0,
        }
    }

    /// The most values the scanner held at once.
    #[cfg(test)]
    pub(super) fn peak_buffered(&self) -> usize {
        self.peak
    }

    fn open(&self, o: &Object) -> Result<Source> {
        let r = BufReader::new(self.table.open_object(o)?);
        Ok(Source {
            reader: Some(superdb::bsup::Reader::new(r)),
            vals: Vec::new(),
            keys: None,
            pos: 0,
        })
    }

    /// Reads more of source `k`'s values if it has none left to return.
    /// `held` is the number of values in the vector being built.
    fn fill(&mut self, k: usize, held: usize) -> Result<()> {
        let src = &mut self.sources[k];
        if src.has_value() {
            return Ok(());
        }
        let Some(reader) = &mut src.reader else {
            return Ok(());
        };
        self.rctx.err()?;
        src.vals.clear();
        src.pos = 0;
        while src.vals.len() < REFILL {
            match reader
                .next_value()
                .map_err(|e| Error::other(e.to_string()))?
            {
                Some(v) => src.vals.push(v),
                None => {
                    src.reader = None;
                    break;
                }
            }
        }
        src.keys = match (&mut self.cmp, from_values(&self.rctx.sctx, &src.vals)) {
            (Some(cmp), Some(vec)) => Some(cmp.eval(&vec)),
            _ => None,
        };
        let buffered = self.sources.iter().map(|s| s.vals.len()).sum::<usize>() + held;
        self.peak = self.peak.max(buffered);
        Ok(())
    }

    /// The source whose next value comes next, if any has one.
    fn next_source(&self) -> Option<usize> {
        let mut best: Option<usize> = None;
        for (k, src) in self.sources.iter().enumerate() {
            if !src.has_value() {
                continue;
            }
            let Some(b) = best else {
                best = Some(k);
                continue;
            };
            let Some(cmp) = &self.cmp else {
                // Without a sort key, the objects one after another.
                break;
            };
            let other = &self.sources[b];
            let (ka, kb) = (
                src.keys.as_ref().expect("keys"),
                other.keys.as_ref().expect("keys"),
            );
            // A strict less keeps equal keys in the earlier object first.
            if cmp.compare(ka, src.pos as u32, kb, other.pos as u32) == std::cmp::Ordering::Less {
                best = Some(k);
            }
        }
        best
    }
}

impl Puller for ObjectScanner {
    fn pull(&mut self, done: bool) -> superdb_runtime::Result<Option<Any>> {
        if done {
            self.slices.clear();
            self.sources.clear();
            return Ok(None);
        }
        let mut out: Vec<Value> = Vec::new();
        while out.len() < BATCH_VALUES {
            if self.sources.is_empty() {
                let Some(slice) = self.slices.pop_front() else {
                    break;
                };
                self.sources = slice.iter().map(|o| self.open(o)).collect::<Result<_>>()?;
            }
            for k in 0..self.sources.len() {
                self.fill(k, out.len())?;
            }
            let Some(k) = self.next_source() else {
                // The slice is done.
                self.sources.clear();
                continue;
            };
            let src = &mut self.sources[k];
            out.push(std::mem::replace(&mut src.vals[src.pos], Value::Null));
            src.pos += 1;
        }
        Ok(from_values(&self.rctx.sctx, &out))
    }
}
