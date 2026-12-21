//! `put` (Go's `runtime/op/put.go`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use superdb::Value;
use superdb_runtime::context::Context;
use superdb_runtime::expr::deref::wrap_error;
use superdb_runtime::expr::{BoxEval, Evaluator};
use superdb_runtime::vio::VecPuller;
use superdb_vector::{Any, DynamicValueBuilder, Error as ErrorVec, from_values, to_values};

use crate::error::Result;
use crate::table::Table;

use super::lookup::{Lookup, deref_path, is_error, key_id};

/// Go's `Putter`: it buffers the rows a query puts into a branch of a
/// table with `put` and writes them to the branch as one commit when the
/// query's changes are flushed (see [`Context::flush`]).  `put` is
/// put-if-absent: a row is buffered only if neither the branch (as of the
/// commit the query reads) nor the buffer has a row with its primary key
/// (the table's primary sort key).  For content-addressed keys, where a
/// key determines its row, this skips rows that are already present
/// without changing the table.  Each buffered row is also put into the
/// lookups of the branch so the query's calls of `get` see it.
pub(crate) struct Putter {
    /// The query's types (not its context, which holds the putter's
    /// flush).
    sctx: superdb::Context,
    table: Table,
    branch: String,
    key_path: Vec<String>,
    state: Mutex<PutterState>,
}

#[derive(Default)]
struct PutterState {
    check: Option<Arc<Lookup>>,
    lookups: Vec<Arc<Lookup>>,
    rows: HashMap<Vec<u8>, Value>,
    /// The IDs of the rows in the order they were put.
    ids: Vec<Vec<u8>>,
}

impl Putter {
    /// Go's `NewPutter`, which registers its flush with `rctx`.
    pub(crate) fn new(
        rctx: &Arc<Context>,
        table: Table,
        branch: &str,
        key_path: Vec<String>,
    ) -> Arc<Putter> {
        let p = Arc::new(Putter {
            sctx: rctx.sctx.clone(),
            table,
            branch: branch.to_string(),
            key_path,
            state: Mutex::default(),
        });
        // The context keeps the putter until it's flushed, after the
        // query's operators are gone.
        let putter = p.clone();
        rctx.on_flush(Arc::new(move || putter.flush().map_err(Into::into)));
        p
    }

    fn state(&self) -> std::sync::MutexGuard<'_, PutterState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Go's `SetCheck`: the lookup the putter checks for keys that are
    /// already present.
    pub(crate) fn set_check(&self, l: Arc<Lookup>) {
        self.state().check = Some(l);
    }

    /// Go's `AddLookup`: a lookup of the putter's branch that buffered
    /// rows are put into, including those already buffered.
    pub(crate) fn add_lookup(&self, l: Arc<Lookup>) {
        let mut st = self.state();
        for id in &st.ids {
            l.put(id.clone(), st.rows[id].clone());
        }
        st.lookups.push(l);
    }

    /// Go's `Put`: puts each of `rows` if its key is absent and returns the
    /// rows' keys, with an error for a row that has no key.
    pub(crate) fn put(&self, rows: &[Value]) -> Vec<Value> {
        let sctx = &self.sctx;
        let mut keys = Vec::with_capacity(rows.len());
        let mut ids: Vec<Option<Vec<u8>>> = Vec::with_capacity(rows.len());
        for row in rows {
            match deref_path(row, &self.key_path) {
                None | Some(Value::Missing) => {
                    keys.push(wrap_error(
                        &format!("put: value has no primary key {}", self.key_path.join(".")),
                        row,
                    ));
                    ids.push(None);
                }
                Some(key) if is_error(key) => {
                    keys.push(key.clone());
                    ids.push(None);
                }
                Some(key) => {
                    keys.push(key.clone());
                    ids.push(Some(key_id(sctx, key)));
                }
            }
        }
        let mut st = self.state();
        // Check the branch for the keys that aren't buffered.
        let mut check_keys = Vec::new();
        let mut check_slots = Vec::new();
        for (k, id) in ids.iter().enumerate() {
            if let Some(id) = id
                && !st.rows.contains_key(id)
            {
                check_keys.push(keys[k].clone());
                check_slots.push(k);
            }
        }
        let mut present = vec![false; rows.len()];
        if let Some(check) = st.check.clone()
            && !check_keys.is_empty()
        {
            match check.get(&check_keys) {
                Err(e) => {
                    let err = Value::Error(Box::new(Value::String(format!("put: {e}"))));
                    for &k in &check_slots {
                        keys[k] = err.clone();
                        ids[k] = None;
                    }
                }
                Ok(found) => {
                    for (j, row) in found.iter().enumerate() {
                        if row.is_some() {
                            present[check_slots[j]] = true;
                        }
                    }
                }
            }
        }
        for (k, id) in ids.into_iter().enumerate() {
            let Some(id) = id else {
                continue;
            };
            if st.rows.contains_key(&id) || present[k] {
                continue;
            }
            let row = rows[k].clone();
            for l in &st.lookups {
                l.put(id.clone(), row.clone());
            }
            st.rows.insert(id.clone(), row);
            st.ids.push(id);
        }
        keys
    }

    /// Go's `Flush`: writes the buffered rows to the branch as one commit.
    pub(crate) fn flush(&self) -> Result<()> {
        let rows: Vec<Value> = {
            let mut st = self.state();
            if st.ids.is_empty() {
                return Ok(());
            }
            // The flushed rows stay in the lookups, so later puts in the
            // query (e.g., after a load flushes) still find them.
            let ids = std::mem::take(&mut st.ids);
            let mut rows = std::mem::take(&mut st.rows);
            ids.iter()
                .map(|id| rows.remove(id).expect("a row"))
                .collect()
        };
        // The query's context may be canceled when its output is done,
        // before its changes are flushed, so the commit runs in a context
        // of its own (Go's context.WithoutCancel).
        let ctx = Context::new(self.sctx.clone());
        let branch = self.table.open_branch_by_name(&self.branch)?;
        let vecs = from_values(&ctx.sctx, &rows).into_iter().collect();
        branch.load(&ctx, &mut VecPuller::new(vecs), "", "", "")?;
        Ok(())
    }
}

/// Go's `Put`: puts the value of its row expression into a table (see
/// [`Putter`]) and evaluates to a ref to the row, i.e., the value's
/// primary key with a ref type for the table.
pub(crate) struct Put {
    rctx: Arc<Context>,
    putter: Arc<Putter>,
    row: BoxEval,
}

impl Put {
    pub(crate) fn new(rctx: &Arc<Context>, putter: Arc<Putter>, row: BoxEval) -> Put {
        Put {
            rctx: rctx.clone(),
            putter,
            row,
        }
    }
}

impl Evaluator for Put {
    fn eval(&mut self, this: &Any) -> Any {
        let sctx = &self.rctx.sctx;
        let vec = self.row.eval(this);
        let vals = match to_values(&vec) {
            Ok(vals) => vals,
            Err(e) => return ErrorVec::new_string(sctx, &format!("put: {e}"), vec.len()).into(),
        };
        let rows: Vec<Value> = vals.iter().filter(|v| !is_error(v)).cloned().collect();
        let mut keys = self.putter.put(&rows).into_iter();
        let table = self.putter.table.id().0;
        let mut b = DynamicValueBuilder::new();
        for v in &vals {
            if is_error(v) {
                b.write_value(sctx, v);
                continue;
            }
            let key = keys.next().expect("a key");
            if is_error(&key) {
                b.write_value(sctx, &key);
                continue;
            }
            let Ok(key_type) = key.try_typ(sctx) else {
                b.write_value(sctx, &key);
                continue;
            };
            match sctx.lookup_type_ref(&table, &key_type) {
                superdb::Type::Ref(r) => b.write_value(sctx, &Value::Ref(r, Box::new(key))),
                _ => unreachable!("a ref type"),
            }
        }
        b.build(sctx)
    }
}
