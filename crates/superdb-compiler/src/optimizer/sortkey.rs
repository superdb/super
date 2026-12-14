//! Sort keys.
//!
//! Go: `order/sortkey.go` (`SortKey`, `SortKeys`) and the methods of
//! `order.Which` that the optimizer uses.

use superdb_dag::{Nulls, Which};

/// Go's `order.SortKey`.
#[derive(Clone, Debug, PartialEq)]
pub struct SortKey {
    pub order: Which,
    pub path: Vec<String>,
}

impl SortKey {
    pub fn new(order: Which, path: Vec<String>) -> SortKey {
        SortKey { order, path }
    }
}

/// Go's `order.SortKeys`.  Go's nil and empty `SortKeys` are both "no
/// order" (`IsNil`), as an empty `Vec` is here.
pub type SortKeys = Vec<SortKey>;

/// Go's `SortKeys.Primary`.
pub fn primary(keys: &SortKeys) -> Option<&SortKey> {
    keys.first()
}

/// Go's `Which.Reverse`.
pub fn reverse(w: Which) -> Which {
    match w {
        Which::Asc => Which::Desc,
        Which::Desc => Which::Asc,
    }
}

/// Go's `Which.NullsMax`.
pub fn nulls_max(w: Which, nulls_max: bool) -> Nulls {
    if w == Which::Asc && nulls_max || w == Which::Desc && !nulls_max {
        Nulls::Last
    } else {
        Nulls::First
    }
}
