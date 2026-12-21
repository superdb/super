//! Vectors of IP addresses.
//!
//! Go source: `vector/ip.go`.

use crate::scode::Addr;
use crate::{Any, format};

/// A vector of IP addresses (Go's `IP`).
#[derive(Clone, Debug, Default)]
pub struct Ip {
    /// The values.
    pub values: Vec<Addr>,
}

impl Ip {
    /// Go's `NewIP`.
    pub fn new(values: Vec<Addr>) -> Ip {
        Ip { values }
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

/// Go's `IPValue`: the value at `slot` of `val`, which must be of kind
/// [`Kind::Ip`](crate::Kind::Ip).
pub fn ip_value(val: &Any, slot: u32) -> Addr {
    match val {
        Any::Ip(v) => v.values[slot as usize],
        Any::Const(v) => ip_value(&v.any, 0),
        Any::Dict(v) => match &v.any {
            Any::Ip(ip) => ip.values[v.index[slot as usize] as usize],
            _ => panic!("ip_value: {}", format(val)),
        },
        Any::View(v) => ip_value(&v.any, v.index[slot as usize]),
        _ => panic!("ip_value: {}", format(val)),
    }
}
