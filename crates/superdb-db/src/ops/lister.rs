//! The lister and slicer (Go's `runtime/op/lister.go`, `slicer.go` and
//! `pruner.go`).
//!
//! The lister returns a table's data objects at a commit, one
//! `data.Object` value per vector, in the order a scan reads them (see
//! [`lister_order`]), skipping those the scan's key pruner rules out.  The
//! slicer groups the objects whose key ranges overlap into `data.Partition`
//! values, so a table scanner can merge each partition's objects on the
//! table's sort key.

use std::cmp::Ordering;
use std::collections::VecDeque;
use std::sync::Arc;

use superdb::{Marshaler, Value};
use superdb_dag::{Nulls, Uuid, Which};
use superdb_runtime::context::Context;
use superdb_runtime::error::{Error as RtError, Result as RtResult};
use superdb_runtime::expr::BoxEval;
use superdb_runtime::vio::{BoxPuller, Puller};
use superdb_vector::{Any, from_values, to_value};

use crate::commits::{View, to_objects};
use crate::data::{Object, Partition, lister_order};
use crate::error::Result;
use crate::extent::ValueCompare;
use crate::table::{Table, package_marshaler};

/// Go's `pruner`: a predicate on a data object's metadata (its `min` and
/// `max`) that is true if the object can't hold a value the scan needs.
pub(crate) struct Pruner {
    pred: BoxEval,
}

impl Pruner {
    pub(crate) fn new(pred: BoxEval) -> Pruner {
        Pruner { pred }
    }

    /// Go's `prune`: whether `vec`, a vector of one object's metadata, is
    /// ruled out.  Only a true result prunes: an error or null keeps the
    /// object.
    fn prune(&mut self, vec: &Any) -> bool {
        let result = self.pred.eval(vec);
        matches!(to_value(&result, 0), Ok(Value::Bool(true)))
    }
}

/// The value of `v` marshaled as Go marshals the lister's and slicer's
/// metadata (`data.Object`, `data.Partition`), as a vector of one value.
pub(crate) fn marshal_vec<T: superdb::Marshal>(
    sctx: &superdb::Context,
    m: &Marshaler,
    v: &T,
) -> RtResult<Any> {
    let val = m.marshal(v).map_err(|e| RtError::new(e.to_string()))?;
    Ok(from_values(sctx, &[val]).expect("one value"))
}

/// The one value of `vec`, a vector of a lister's or slicer's metadata
/// (Go's "multi-valued batch" error if it has more).
pub(crate) fn one_value(vec: &Any, what: &str) -> RtResult<Value> {
    if vec.len() != 1 {
        return Err(RtError::new(format!(
            "system error: {what} encountered multi-valued batch"
        )));
    }
    to_value(vec, 0).map_err(|e| RtError::new(e.to_string()))
}

/// Go's `Lister`.
pub(crate) struct Lister {
    sctx: superdb::Context,
    marshaler: Marshaler,
    objects: VecDeque<Object>,
    pruner: Option<Pruner>,
}

impl Lister {
    /// Go's `NewLister`: the objects of `table` at `commit`.
    pub(crate) fn new(
        rctx: &Arc<Context>,
        table: &Table,
        commit: Uuid,
        pruner: Option<Pruner>,
    ) -> Result<Lister> {
        let snap = table.snapshot(commit)?;
        let objects = to_objects(&snap.select(None, table.order()));
        Ok(Lister::from_objects(rctx, table, objects, pruner))
    }

    /// Go's `NewListerFromObjects`: orders the objects by ID, which orders
    /// them by when they were written, so the scan is deterministic, and
    /// then, if the table is sorted, by key range, keeping write order for
    /// equal ranges.
    pub(crate) fn from_objects(
        rctx: &Arc<Context>,
        table: &Table,
        mut objects: Vec<Object>,
        pruner: Option<Pruner>,
    ) -> Lister {
        lister_order(
            &mut objects,
            table.config.sort_keys.first().map(|k| k.order),
        );
        Lister {
            sctx: rctx.sctx.clone(),
            marshaler: package_marshaler(&rctx.sctx),
            objects: objects.into(),
            pruner,
        }
    }
}

impl Puller for Lister {
    fn pull(&mut self, _done: bool) -> RtResult<Option<Any>> {
        while let Some(o) = self.objects.pop_front() {
            let vec = marshal_vec(&self.sctx, &self.marshaler, &o)?;
            if let Some(p) = &mut self.pruner
                && p.prune(&vec)
            {
                continue;
            }
            return Ok(Some(vec));
        }
        Ok(None)
    }
}

/// Go's `Slicer`: it pulls data objects and groups each run of objects
/// whose key ranges overlap any object of the run into a partition, which
/// gives a sequence of non-overlapping partitions (since the objects come
/// in key order).
pub(crate) struct Slicer {
    sctx: superdb::Context,
    parent: BoxPuller,
    marshaler: Marshaler,
    objects: Vec<Object>,
    /// Go compares key ranges in ascending order whatever the table's
    /// order, which is enough to tell whether they overlap.
    cmp: ValueCompare,
    min: Option<Value>,
    max: Option<Value>,
}

impl Slicer {
    /// Go's `NewSlicer`.
    pub(crate) fn new(rctx: &Arc<Context>, parent: BoxPuller) -> Slicer {
        Slicer {
            sctx: rctx.sctx.clone(),
            parent,
            marshaler: package_marshaler(&rctx.sctx),
            objects: Vec::new(),
            cmp: ValueCompare::new(Which::Asc, Nulls::Last),
            min: None,
            max: None,
        }
    }

    /// Go's `nextPartition`: the collected objects as a partition, if any.
    fn next_partition(&mut self) -> RtResult<Option<Any>> {
        if self.objects.is_empty() {
            return Ok(None);
        }
        let mut min = &self.objects[0].min;
        let mut max = &self.objects[0].max;
        for o in &self.objects[1..] {
            if self.cmp.compare(&o.min, min) == Ordering::Less {
                min = &o.min;
            }
            if self.cmp.compare(&o.max, max) == Ordering::Greater {
                max = &o.max;
            }
        }
        let part = Partition {
            min: min.clone(),
            max: max.clone(),
            objects: Some(std::mem::take(&mut self.objects)),
        };
        marshal_vec(&self.sctx, &self.marshaler, &part).map(Some)
    }

    /// Go's `stash`: adds `o` to the run, first returning the run as a
    /// partition if `o` doesn't overlap it.
    fn stash(&mut self, o: Object) -> RtResult<Option<Any>> {
        let mut vec = None;
        if let (false, Some(min), Some(max)) = (self.objects.is_empty(), &self.min, &self.max)
            && (self.cmp.compare(&o.max, min) == Ordering::Less
                || self.cmp.compare(&o.min, max) == Ordering::Greater)
        {
            vec = self.next_partition()?;
            self.min = None;
            self.max = None;
        }
        if self
            .min
            .as_ref()
            .is_none_or(|m| self.cmp.compare(m, &o.min) == Ordering::Greater)
        {
            self.min = Some(o.min.clone());
        }
        if self
            .max
            .as_ref()
            .is_none_or(|m| self.cmp.compare(m, &o.max) == Ordering::Less)
        {
            self.max = Some(o.max.clone());
        }
        self.objects.push(o);
        Ok(vec)
    }
}

impl Puller for Slicer {
    fn pull(&mut self, done: bool) -> RtResult<Option<Any>> {
        if done {
            self.objects.clear();
            self.min = None;
            self.max = None;
            self.parent.pull(true)?;
            return Ok(None);
        }
        loop {
            let Some(vec) = self.parent.pull(false)? else {
                return self.next_partition();
            };
            let val = one_value(&vec, "Slicer")?;
            let object = Object::from_value(&val)?;
            if let Some(vec) = self.stash(object)? {
                return Ok(Some(vec));
            }
        }
    }
}
