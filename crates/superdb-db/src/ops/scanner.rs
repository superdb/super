//! The table scanner (Go's `runtime/op/tablescanner.go` and
//! `Table.NewReader`).
//!
//! A table scanner pulls partitions (or single objects) from its parent,
//! a slicer or lister, and scans each in turn: it reads each object of a
//! partition with the BSUP vector reader, which loads only the scan's
//! projection and applies its data filter, and merges the objects of a
//! partition on the table's sort key with the writer's comparator, so a
//! partition's values come out in the table's order.

use std::io;
use std::sync::{Arc, Mutex};

use superdb::Value;
use superdb::bsup::{ReadAt, Seekable, Stream};
use superdb_runtime::bsupio::{Pushdown, Reader};
use superdb_runtime::context::Context;
use superdb_runtime::error::{Error as RtError, Result as RtResult};
use superdb_runtime::expr::BoxEval;
use superdb_runtime::op::filter::apply_mask;
use superdb_runtime::vio::{BoxPuller, Puller};
use superdb_vector::Any;

use crate::data::{Object, Partition};
use crate::storage;
use crate::table::Table;
use crate::writer::{new_sort_key_expr, nulls_max, sort_comparator};
use superdb_dag::Which;

use super::lister::one_value;
use super::merge::{ObjectMerge, Open, PrimaryKey, Source};

/// A filter applied to the values of each object scanned (Go's
/// `FilterFactory`, which makes an evaluator per object scanner since
/// they run concurrently; here they share one).
pub(crate) type Filter = Arc<Mutex<BoxEval>>;

/// Go's `TableScanner`.
pub(crate) struct TableScanner {
    rctx: Arc<Context>,
    parent: BoxPuller,
    table: Table,
    pushdown: Pushdown,
    scanner: Option<BoxPuller>,
    done: bool,
    err: Option<RtError>,
}

impl TableScanner {
    /// Go's `NewTableScanner`.  Go also passes the scan's key pruner,
    /// which its object scanners ignore (the lister prunes).
    pub(crate) fn new(
        rctx: &Arc<Context>,
        parent: BoxPuller,
        table: Table,
        pushdown: Pushdown,
    ) -> TableScanner {
        TableScanner {
            rctx: rctx.clone(),
            parent,
            table,
            pushdown,
            scanner: None,
            done: false,
            err: None,
        }
    }

    fn close(&mut self, err: Option<RtError>) -> RtResult<Option<Any>> {
        self.err = err.clone();
        self.done = true;
        match err {
            Some(e) => Err(e),
            None => Ok(None),
        }
    }

    fn next(&mut self) -> RtResult<Option<Any>> {
        loop {
            if self.scanner.is_none() {
                let Some(vec) = self.parent.pull(false)? else {
                    return Ok(None);
                };
                let val = one_value(&vec, "SequenceScanner")?;
                let (scanner, _) =
                    new_scanner(&self.rctx, &self.table, &self.pushdown, None, &val)?;
                self.scanner = Some(scanner);
            }
            match self.scanner.as_mut().expect("a scanner").pull(false)? {
                Some(vec) => return Ok(Some(vec)),
                None => self.scanner = None,
            }
        }
    }
}

impl Puller for TableScanner {
    fn pull(&mut self, done: bool) -> RtResult<Option<Any>> {
        if self.done {
            return match &self.err {
                Some(e) => Err(e.clone()),
                None => Ok(None),
            };
        }
        if done {
            let r = match self.scanner.take() {
                Some(mut s) => s.pull(true).err(),
                None => None,
            };
            // Unlike Go, done also stops the parent, a slicer or lister.
            let _ = self.parent.pull(true);
            return self.close(r);
        }
        match self.next() {
            Ok(Some(vec)) => Ok(Some(vec)),
            Ok(None) => self.close(None),
            Err(e) => self.close(Some(e)),
        }
    }
}

/// Go's `newScanner`: a scanner of the objects of `val`, a `data.Object`
/// or a `data.Partition`, and the first of them.
pub(crate) fn new_scanner(
    rctx: &Arc<Context>,
    table: &Table,
    pushdown: &Pushdown,
    filter: Option<&Filter>,
    val: &Value,
) -> RtResult<(BoxPuller, Object)> {
    let Value::Named(named, _) = val else {
        return Err(RtError::new(
            "system error: SequenceScanner encountered unnamed object",
        ));
    };
    let objects = if (named.scope(), named.name()) == (crate::data::PKG, "Object") {
        vec![Object::from_value(val)?]
    } else {
        Partition::from_value(val)?.objects.unwrap_or_default()
    };
    let Some(first) = objects.first().cloned() else {
        return Err(RtError::new("system error: partition has no objects"));
    };
    let scanner = new_objects_scanner(rctx, table, &objects, pushdown, filter)?;
    Ok((scanner, first))
}

/// Go's `newObjectsScanner`: the values of `objects`, merged on the
/// table's sort key if there are more than one.  Go merges them with a
/// goroutine per object; here they're merged on the caller's thread, each
/// opened only when its values may come next (see [`ObjectMerge`]).
pub(crate) fn new_objects_scanner(
    rctx: &Arc<Context>,
    table: &Table,
    objects: &[Object],
    pushdown: &Pushdown,
    filter: Option<&Filter>,
) -> RtResult<BoxPuller> {
    let scanner = |o: &Object| -> RtResult<BoxPuller> {
        let reader = object_reader(rctx, table, o, pushdown.clone())?;
        Ok(match filter {
            Some(f) => Box::new(FilterScanner {
                reader: Some(reader),
                filter: f.clone(),
            }),
            None => reader,
        })
    };
    if let [o] = objects {
        return scanner(o);
    }
    let keys = &table.config.sort_keys;
    let primary = keys.first().map(|k| PrimaryKey {
        eval: new_sort_key_expr(rctx, &k.path),
        order: k.order,
        nulls: nulls_max(k.order),
        more: keys.len() > 1,
    });
    let order = keys.first().map(|k| k.order);
    let sources = objects
        .iter()
        .map(|o| {
            let (rctx, table, o, pushdown) =
                (rctx.clone(), table.clone(), o.clone(), pushdown.clone());
            let filter = filter.cloned();
            let first = order.map(|order| match order {
                Which::Asc => o.min.clone(),
                Which::Desc => o.max.clone(),
            });
            let open: Open = Box::new(move || {
                let reader = object_reader(&rctx, &table, &o, pushdown)?;
                Ok(match filter {
                    Some(f) => Box::new(FilterScanner {
                        reader: Some(reader),
                        filter: f,
                    }) as BoxPuller,
                    None => reader,
                })
            });
            Source { first, open }
        })
        .collect();
    let cmp = sort_comparator(rctx, keys);
    Ok(Box::new(ObjectMerge::new(rctx, sources, cmp, primary)))
}

/// Go's `Table.NewReader`: a reader of the values of `object` with
/// `pushdown`.  An object is read by random access, as a file is, if its
/// storage can read at an offset, and as a stream otherwise.
pub(crate) fn object_reader(
    rctx: &Arc<Context>,
    table: &Table,
    object: &Object,
    pushdown: Pushdown,
) -> RtResult<BoxPuller> {
    // Each object is read on the scan's thread, as Go's table scanner
    // reads it: a query's parallelism comes from scanning partitions on
    // parallel paths, and a merge may have many objects open at once.
    let pushdown = Pushdown {
        concurrent_readers: 1,
        ..pushdown
    };
    let r = table.open_object(object)?;
    Ok(Box::new(match r.size() {
        Ok(size) => {
            let seekable = Seekable::new(Arc::new(StorageReadAt::new(r, size)));
            Reader::from_seekable(rctx, seekable, pushdown)?
        }
        Err(_) => Reader::from_frames(rctx, Box::new(Stream::new(r)), pushdown),
    }))
}

/// A storage object read at offsets (Go passes its `storage.Reader`, an
/// `io.ReaderAt`, to the BSUP reader).
pub(crate) struct StorageReadAt {
    r: Mutex<Box<dyn storage::Reader>>,
    /// The object read without the lock, if its engine's readers can be
    /// ([`storage::Reader::shared`]).
    shared: Option<Arc<dyn ReadAt>>,
    size: u64,
}

impl StorageReadAt {
    pub(crate) fn new(r: Box<dyn storage::Reader>, size: u64) -> StorageReadAt {
        StorageReadAt {
            shared: r.shared(),
            r: Mutex::new(r),
            size,
        }
    }
}

impl ReadAt for StorageReadAt {
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        if let Some(r) = &self.shared {
            return r.read_exact_at(buf, off);
        }
        let r = self.r.lock().unwrap_or_else(|e| e.into_inner());
        let mut n = 0;
        while n < buf.len() {
            match r.read_at(&mut buf[n..], off + n as u64)? {
                0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                k => n += k,
            }
        }
        Ok(())
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.size)
    }
}

/// Go's `filterScanner`: the values of an object's reader that pass a
/// filter.
struct FilterScanner {
    reader: Option<BoxPuller>,
    filter: Filter,
}

impl Puller for FilterScanner {
    fn pull(&mut self, done: bool) -> RtResult<Option<Any>> {
        loop {
            let Some(reader) = &mut self.reader else {
                return Ok(None);
            };
            let vec = match reader.pull(done) {
                Ok(Some(vec)) => vec,
                r => {
                    self.reader = None;
                    return r;
                }
            };
            let mask = self
                .filter
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .eval(&vec);
            if let Some(vec) = apply_mask(&vec, &mask) {
                return Ok(Some(vec));
            }
        }
    }
}
