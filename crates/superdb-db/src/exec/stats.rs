//! The size and key span of a table or branch (Go's `runtime/exec`
//! `stats.go`), which the service reports at `/table/{table}/stats`.

use superdb::Value;
use superdb::marshal::{GoType, Marshal, Marshaler};
use superdb::ser::Timestamp;
use superdb_dag::Which;

use crate::branch::Branch;
use crate::commits::View;
use crate::extent::Span;
use crate::table::Table;

/// A span of time (Go's `nano.Span`): a start and a duration in
/// nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NanoSpan {
    pub ts: i64,
    pub dur: i64,
}

/// Go's `nano.Duration`, an int64 of nanoseconds that the marshaler
/// names (as "nano.Duration" with package names).
struct NanoDuration(i64);

impl Marshal for NanoDuration {
    fn lookup_type(m: &Marshaler) -> superdb::Result<superdb::Type> {
        m.lookup_type::<i64>()
    }

    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_value(&self.0)
    }

    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "Duration",
            path: "github.com/superdb/super/pkg/nano",
        })
    }
}

impl Marshal for NanoSpan {
    fn lookup_type(m: &Marshaler) -> superdb::Result<superdb::Type> {
        m.lookup_type_record(vec![
            ("ts", m.lookup_type::<Timestamp>()?),
            ("dur", m.lookup_type::<NanoDuration>()?),
        ])
    }

    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("ts", m.encode_value(&Timestamp(self.ts))?),
            ("dur", m.encode_value(&NanoDuration(self.dur))?),
        ])
    }

    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "Span",
            path: "github.com/superdb/super/pkg/nano",
        })
    }
}

/// Go's `TableStats` (and `BranchStats`, which has the same fields): the
/// total size of the data objects and, if the primary sort key is a
/// timestamp, the span of time they cover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableStats {
    pub size: i64,
    pub span: Option<NanoSpan>,
}

/// Go's `BranchStats`.
pub type BranchStats = TableStats;

impl Marshal for TableStats {
    fn lookup_type(m: &Marshaler) -> superdb::Result<superdb::Type> {
        m.lookup_type_record(vec![
            ("size", m.lookup_type::<i64>()?),
            ("span", m.lookup_type::<Option<NanoSpan>>()?),
        ])
    }

    fn encode_any(&self, m: &Marshaler) -> superdb::Result<Value> {
        m.encode_record(vec![
            ("size", m.encode_value(&self.size)?),
            ("span", m.encode_value(&self.span)?),
        ])
    }

    fn go_type() -> Option<GoType> {
        Some(GoType {
            name: "TableStats",
            path: "github.com/superdb/super/runtime/exec",
        })
    }
}

/// Go's `GetTableStats`: the stats of `table`'s data objects in `snap`.
/// Without a sort key, only the size.
pub fn table_stats(table: &Table, snap: &dyn View) -> TableStats {
    match table.config.sort_keys.first() {
        None => TableStats {
            size: snap.select(None, Which::Asc).iter().map(|o| o.size).sum(),
            span: None,
        },
        Some(key) => stats(snap, key.order),
    }
}

/// Go's `GetBranchStats`: the stats of `branch`'s data objects in `snap`.
pub fn branch_stats(branch: &Branch, snap: &dyn View) -> BranchStats {
    let order = branch
        .table()
        .config
        .sort_keys
        .first()
        .map_or(Which::Asc, |k| k.order);
    stats(snap, order)
}

fn stats(snap: &dyn View, order: Which) -> TableStats {
    let mut info = TableStats::default();
    let mut span: Option<Span> = None;
    for o in snap.select(None, order) {
        info.size += o.size;
        match &mut span {
            None => span = Some(Span::from_order(o.min.clone(), o.max.clone(), Which::Asc)),
            Some(s) => {
                s.extend(&o.min);
                s.extend(&o.max);
            }
        }
    }
    if let Some(s) = span
        && let (Value::Timestamp(first), Value::Timestamp(last)) = (s.first(), s.last())
    {
        let (first, last) = if last < first {
            (*last, *first)
        } else {
            (*first, *last)
        };
        // Go's nano.NewSpanTs(first, last+1).
        info.span = Some(NanoSpan {
            ts: first,
            dur: last + 1 - first,
        });
    }
    info
}
