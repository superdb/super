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

/// Go's `order.ParseSortKeys`.
pub fn parse_sort_keys(s: &str) -> Result<SortKeys, String> {
    if s.is_empty() {
        return Ok(Vec::new());
    }
    let mut keys = Vec::new();
    for part in s.split(',') {
        let mut which = Which::Asc;
        let (key, suffix) = match part.split_once(':') {
            Some((k, suf)) => (k, Some(suf)),
            None => (part, None),
        };
        if let Some(suffix) = suffix {
            if suffix.contains(':') {
                return Err(format!(
                    "only one order allowed for sort key {}",
                    superdb_sio::go_quote(part.as_bytes())
                ));
            }
            which = match suffix.to_lowercase().as_str() {
                "asc" => Which::Asc,
                "desc" => Which::Desc,
                _ => return Err(format!("unknown order: {suffix}")),
            };
        }
        if key.is_empty() {
            return Err(format!(
                "missing field in sort key {}",
                superdb_sio::go_quote(s.as_bytes())
            ));
        }
        let mut path: Vec<String> = key.split('.').map(String::from).collect();
        if path.len() == 1 && path[0] == "this" {
            path.clear();
        }
        keys.push(SortKey::new(which, path));
    }
    Ok(keys)
}
