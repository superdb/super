//! Vectors of networks.
//!
//! Go source: `vector/net.go`.

use crate::scode::Prefix;
use crate::{Any, format};

/// A vector of networks.
#[derive(Clone, Debug, Default)]
pub struct Net {
    /// The values.
    pub values: Vec<Prefix>,
}

impl Net {
    /// Go's `NewNet`.
    pub fn new(values: Vec<Prefix>) -> Net {
        Net { values }
    }

    /// Returns the number of values.
    pub fn len(&self) -> u32 {
        self.values.len() as u32
    }

    /// Returns true if there are no values.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// Go's `NetValue`: the value at `slot` of `val`, which must be of kind
/// [`Kind::Net`](crate::Kind::Net).
pub fn net_value(val: &Any, slot: u32) -> Prefix {
    match val {
        Any::Net(v) => v.values[slot as usize],
        Any::Const(v) => net_value(&v.any, 0),
        Any::Dict(v) => match &v.any {
            Any::Net(n) => n.values[v.index[slot as usize] as usize],
            _ => panic!("net_value: {}", format(val)),
        },
        Any::View(v) => net_value(&v.any, v.index[slot as usize]),
        _ => panic!("net_value: {}", format(val)),
    }
}
