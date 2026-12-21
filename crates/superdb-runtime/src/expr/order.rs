//! The order of values of complex types, as the comparison operators see
//! it (Go's `orderValues`, `orderMixed` and their helpers in
//! `runtime/expr/compare.go`).
//!
//! These work on the serialized bodies of values (see
//! [`superdb_vector::scode`]) rather than on vectors, since Go compares
//! values of complex types one at a time.
//!
//! Each function returns `None` for values that are unequal but have no
//! order, such as values of different types in a union, which is Go's
//! `(0, false)`.

use std::cmp::Ordering;
use std::net::IpAddr;

use superdb_vector::scode::{self, Iter};
use superdb_vector::types::{Field, Primitive, Type, TypeView, view};

use super::coerce::{compare_floats, is_float, is_integer, is_signed, is_unsigned};

/// Go's `orderValues`: compares `a` and `b`, the bodies of two values of
/// type `typ`.  Null orders after any other value, enums order by the
/// order in which their symbols are declared, and type values by
/// `super.CompareTypes`.  Arrays order by their first elements that
/// aren't equal, with the shorter first when it has no such element; sets
/// likewise with their elements in ascending order; maps likewise with
/// their entries in ascending order of their keys; and records by their
/// first fields that aren't equal.
pub fn order_values(sctx: &superdb::Context, typ: &Type, a: &[u8], b: &[u8]) -> Option<Ordering> {
    // Values nest as deeply as the parser and readers allow.
    superdb_vector::stack::grow(|| order_values_inner(sctx, typ, a, b))
}

fn order_values_inner(sctx: &superdb::Context, typ: &Type, a: &[u8], b: &[u8]) -> Option<Ordering> {
    let typ = typ.under();
    if *typ == Type::NULL {
        // A value of type null (Go's nil body) equals another.
        return Some(Ordering::Equal);
    }
    if a == b {
        return Some(Ordering::Equal);
    }
    match view(typ) {
        TypeView::Union(types) => {
            let (atag, a) = scode::untag(a);
            let (btag, b) = scode::untag(b);
            let (atyp, btyp) = (types.get(atag)?, types.get(btag)?);
            let (anull, bnull) = (*atyp == Type::NULL, *btyp == Type::NULL);
            if anull || bnull {
                return Some(anull.cmp(&bnull));
            }
            if atag != btag {
                return None;
            }
            order_values(sctx, atyp, a, b)
        }
        TypeView::Array(elem) => order_lists(sctx, elem, Iter::new(a), elem, Iter::new(b)),
        TypeView::Set(elem) => order_sets(sctx, elem, a, elem, b),
        TypeView::Record(fields) => order_records(sctx, fields, a, fields, b),
        TypeView::Map(k, v) => order_maps(sctx, (k, v), a, (k, v), b),
        // A value is the index of its symbol.
        TypeView::Enum(_) => Some(scode::decode_uint(a).cmp(&scode::decode_uint(b))),
        TypeView::Option(inner) => {
            // None equals only none, which has the same bytes.
            let (a, b) = (scode::decode_option(a)?, scode::decode_option(b)?);
            order_values(sctx, inner, a, b)
        }
        TypeView::Primitive(p) => order_primitives(sctx, p, a, b),
        _ => None,
    }
}

/// [`order_values`] for values of a primitive type.
fn order_primitives(sctx: &superdb::Context, p: Primitive, a: &[u8], b: &[u8]) -> Option<Ordering> {
    let id = p.id();
    if is_signed(id) {
        return Some(scode::decode_int(a).cmp(&scode::decode_int(b)));
    }
    if is_unsigned(id) {
        return Some(scode::decode_uint(a).cmp(&scode::decode_uint(b)));
    }
    if is_float(id) {
        return Some(compare_floats(
            scode::decode_float(a),
            scode::decode_float(b),
        ));
    }
    match p {
        Primitive::Bool => Some(scode::decode_bool(a).cmp(&scode::decode_bool(b))),
        Primitive::String | Primitive::Bytes => Some(a.cmp(b)),
        Primitive::Ip => Some(compare_ip_bodies(a, b)),
        Primitive::Net => Some(compare_nets(&scode::decode_net(a), &scode::decode_net(b))),
        Primitive::Uuid => Some(a.cmp(b)),
        Primitive::Type => {
            let atyp = sctx.lookup_by_value(a).ok()?;
            let btyp = sctx.lookup_by_value(b).ok()?;
            Some(superdb::compare_types(&atyp, &btyp))
        }
        _ => None,
    }
}

/// Go's `orderMixed`: [`order_values`] for `a` of type `atyp` and `b` of
/// type `btyp`, which are the same type or have a comparison type (e.g.,
/// when one of them couldn't be cast to it).  Integers and floats of
/// different types order by value.
pub fn order_mixed(
    sctx: &superdb::Context,
    atyp: &Type,
    a: &[u8],
    btyp: &Type,
    b: &[u8],
) -> Option<Ordering> {
    superdb_vector::stack::grow(|| order_mixed_inner(sctx, atyp, a, btyp, b))
}

fn order_mixed_inner(
    sctx: &superdb::Context,
    atyp: &Type,
    a: &[u8],
    btyp: &Type,
    b: &[u8],
) -> Option<Ordering> {
    let (mut atyp, mut btyp) = (atyp.under(), btyp.under());
    if atyp == btyp {
        return order_values(sctx, atyp, a, b);
    }
    let (mut a, mut b) = (a, b);
    let aunion = matches!(view(atyp), TypeView::Union(_));
    let bunion = matches!(view(btyp), TypeView::Union(_));
    if aunion || bunion {
        if let TypeView::Union(types) = view(atyp) {
            let (tag, body) = scode::untag(a);
            (atyp, a) = (types.get(tag)?, body);
        }
        if let TypeView::Union(types) = view(btyp) {
            let (tag, body) = scode::untag(b);
            (btyp, b) = (types.get(tag)?, body);
        }
        let (anull, bnull) = (*atyp == Type::NULL, *btyp == Type::NULL);
        if anull || bnull {
            return Some(anull.cmp(&bnull));
        }
        // A value keeps its type in a union.
        if atyp != btyp {
            return None;
        }
        return order_values(sctx, atyp, a, b);
    }
    // A null (Go's nil body) orders after any other value.
    let (anull, bnull) = (*atyp == Type::NULL, *btyp == Type::NULL);
    if anull || bnull {
        return Some(anull.cmp(&bnull));
    }
    match (view(atyp), view(btyp)) {
        (TypeView::Array(at), TypeView::Array(bt)) => {
            return order_lists(sctx, at, Iter::new(a), bt, Iter::new(b));
        }
        (TypeView::Set(at), TypeView::Set(bt)) => return order_sets(sctx, at, a, bt, b),
        (TypeView::Record(af), TypeView::Record(bf)) => {
            return order_records(sctx, af, a, bf, b);
        }
        (TypeView::Map(ak, av), TypeView::Map(bk, bv)) => {
            return order_maps(sctx, (ak, av), a, (bk, bv), b);
        }
        (TypeView::Option(at), TypeView::Option(bt)) => {
            return match (scode::decode_option(a), scode::decode_option(b)) {
                (Some(a), Some(b)) => order_mixed(sctx, at, a, bt, b),
                // None equals only none.
                (None, None) => Some(Ordering::Equal),
                _ => None,
            };
        }
        _ => {}
    }
    let (aid, bid) = (atyp.id(), btyp.id());
    if is_numeric(atyp) && is_numeric(btyp) {
        return Some(order_numbers(aid, a, bid, b));
    }
    None
}

/// Go's `orderLists`: orders the elements of arrays or sets, which have
/// types `atyp` and `btyp`, by their first elements that aren't equal.
fn order_lists(
    sctx: &superdb::Context,
    atyp: &Type,
    mut ait: Iter,
    btyp: &Type,
    mut bit: Iter,
) -> Option<Ordering> {
    while !ait.done() && !bit.done() {
        let ord = order_mixed(sctx, atyp, ait.next_body(), btyp, bit.next_body())?;
        if ord != Ordering::Equal {
            return Some(ord);
        }
    }
    Some((!ait.done()).cmp(&!bit.done()))
}

/// Go's `orderSets`: orders sets like arrays with their elements in
/// ascending order rather than in the order in which they're stored (the
/// order of their encodings), which differs for values that are equal but
/// encoded differently (e.g., 0.0 and -0.0) or of different types.
fn order_sets(
    sctx: &superdb::Context,
    atyp: &Type,
    a: &[u8],
    btyp: &Type,
    b: &[u8],
) -> Option<Ordering> {
    let (av, bv) = (sorted_elems(sctx, atyp, a), sorted_elems(sctx, btyp, b));
    for (x, y) in av.iter().zip(&bv) {
        let ord = order_mixed(sctx, atyp, x, btyp, y)?;
        if ord != Ordering::Equal {
            return Some(ord);
        }
    }
    Some(av.len().cmp(&bv.len()))
}

/// Go's `sortedElems`: the elements of set body `b`, whose elements have
/// type `typ`, in ascending order.
fn sorted_elems<'a>(sctx: &superdb::Context, typ: &Type, b: &'a [u8]) -> Vec<&'a [u8]> {
    let mut elems = Vec::new();
    let mut it = Iter::new(b);
    while !it.done() {
        elems.push(it.next_body());
    }
    sort_by_value(sctx, typ, &mut elems, |e| e);
    elems
}

/// Go's `sortByValue`: sorts `s` (stably) in ascending order of `key`,
/// which gives values of type `typ`, with keys that have no order in the
/// order of their encodings.
fn sort_by_value<T>(sctx: &superdb::Context, typ: &Type, s: &mut [T], key: impl Fn(&T) -> &[u8]) {
    s.sort_by(|x, y| {
        let (kx, ky) = (key(x), key(y));
        match order_values(sctx, typ, kx, ky) {
            Some(ord) if ord != Ordering::Equal => ord,
            _ => kx.cmp(ky),
        }
    });
}

/// Go's `orderRecords`: orders records `a` and `b`, whose types have
/// fields `af` and `bf` with the same names in the same order, by their
/// first fields from left to right that aren't equal.
fn order_records(
    sctx: &superdb::Context,
    af: &[Field],
    a: &[u8],
    bf: &[Field],
    b: &[u8],
) -> Option<Ordering> {
    if af.len() != bf.len() {
        return None;
    }
    let (mut ait, mut bit) = (Iter::new(a), Iter::new(b));
    for (fa, fb) in af.iter().zip(bf) {
        let ord = order_mixed(sctx, &fa.ty, ait.next_body(), &fb.ty, bit.next_body())?;
        if ord != Ordering::Equal {
            return Some(ord);
        }
    }
    Some(Ordering::Equal)
}

/// Go's `orderMaps`: orders maps `a` and `b`, whose key and value types
/// are `at` and `bt`, like sets of entries in ascending order of their
/// keys, by their first entries whose keys or values aren't equal.
fn order_maps(
    sctx: &superdb::Context,
    at: (&Type, &Type),
    a: &[u8],
    bt: (&Type, &Type),
    b: &[u8],
) -> Option<Ordering> {
    let (av, bv) = (sorted_entries(sctx, at.0, a), sorted_entries(sctx, bt.0, b));
    for (x, y) in av.iter().zip(&bv) {
        let ord = order_mixed(sctx, at.0, x.0, bt.0, y.0)?;
        if ord != Ordering::Equal {
            return Some(ord);
        }
        let ord = order_mixed(sctx, at.1, x.1, bt.1, y.1)?;
        if ord != Ordering::Equal {
            return Some(ord);
        }
    }
    Some(av.len().cmp(&bv.len()))
}

/// Go's `sortedEntries`: the (key, value) entries of map body `b`, whose
/// keys have type `key_type`, in ascending order of their keys.
fn sorted_entries<'a>(
    sctx: &superdb::Context,
    key_type: &Type,
    b: &'a [u8],
) -> Vec<(&'a [u8], &'a [u8])> {
    let mut entries = Vec::new();
    let mut it = Iter::new(b);
    while !it.done() {
        let k = it.next_body();
        let v = it.next_body();
        entries.push((k, v));
    }
    sort_by_value(sctx, key_type, &mut entries, |e| e.0);
    entries
}

/// Go's `orderNumbers`: orders integers and floats of different types by
/// value.
fn order_numbers(aid: u32, a: &[u8], bid: u32, b: &[u8]) -> Ordering {
    if is_float(aid) || is_float(bid) {
        compare_floats(to_float(aid, a), to_float(bid, b))
    } else if is_unsigned(aid) && is_unsigned(bid) {
        scode::decode_uint(a).cmp(&scode::decode_uint(b))
    } else if is_signed(aid) && is_signed(bid) {
        scode::decode_int(a).cmp(&scode::decode_int(b))
    } else if is_unsigned(aid) {
        order_uint_int(scode::decode_uint(a), scode::decode_int(b))
    } else {
        order_uint_int(scode::decode_uint(b), scode::decode_int(a)).reverse()
    }
}

/// Go's `orderUintInt`: orders an unsigned integer and a signed one.
pub fn order_uint_int(u: u64, s: i64) -> Ordering {
    if s < 0 {
        return Ordering::Greater;
    }
    u.cmp(&(s as u64))
}

fn to_float(id: u32, b: &[u8]) -> f64 {
    if is_float(id) {
        scode::decode_float(b)
    } else if is_unsigned(id) {
        scode::decode_uint(b) as f64
    } else {
        scode::decode_int(b) as f64
    }
}

/// Go's `isNumeric` in `compare.go`: an integer or float type (not a
/// duration or time).
fn is_numeric(typ: &Type) -> bool {
    matches!(typ, Type::Primitive(_)) && (is_integer(typ.id()) || is_float(typ.id()))
}

/// The bit length of an address as Go's `netip.Addr.BitLen` gives it: 0
/// for Go's zero address (an empty body), 32 for IPv4 and 128 for IPv6.
fn ip_key(a: Option<IpAddr>) -> (u32, u128) {
    match a {
        None => (0, 0),
        Some(IpAddr::V4(a)) => (32, u128::from(u32::from(a))),
        Some(IpAddr::V6(a)) => (128, u128::from(a)),
    }
}

/// Go's `netip.Addr.Compare`: by bit length, then by address.
pub fn compare_ips(a: &scode::Addr, b: &scode::Addr) -> Ordering {
    ip_key(*a).cmp(&ip_key(*b))
}

fn compare_ip_bodies(a: &[u8], b: &[u8]) -> Ordering {
    compare_ips(&scode::decode_ip(a).ok(), &scode::decode_ip(b).ok())
}

/// Go's `netip.Prefix.Compare` (as of Go 1.27, which builds super): by
/// the address masked by the prefix (so by address family first, IPv4
/// before IPv6), then by the prefix length, then by the address itself.
pub fn compare_nets(a: &scode::Prefix, b: &scode::Prefix) -> Ordering {
    let (ak, bk) = (ip_key(Some(a.0)), ip_key(Some(b.0)));
    masked(ak, a.1)
        .cmp(&masked(bk, b.1))
        .then(a.1.cmp(&b.1))
        .then(ak.cmp(&bk))
}

/// Returns the key of an address from `ip_key` with all but its first
/// `bits` bits cleared, as Go's `netip.Prefix.Masked` does.
fn masked((len, addr): (u32, u128), bits: u8) -> (u32, u128) {
    // The address is in the low `len` bits of the u128.
    let bits = u32::from(bits).min(len);
    let host = if bits == len {
        0
    } else {
        (u128::MAX >> (128 - len)) >> bits
    };
    (len, addr & !host)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(s: &str) -> scode::Prefix {
        let (addr, bits) = s.split_once('/').unwrap();
        (addr.parse().unwrap(), bits.parse().unwrap())
    }

    /// Nets are ordered as Go 1.27's `netip.Prefix.Compare` orders them,
    /// which is what super's comparisons, compare() and sort do.
    #[test]
    fn nets() {
        let sorted = [
            "10.0.0.0/8",
            "10.0.0.0/16",
            // By masked address before prefix length.
            "11.0.0.0/8",
            "192.168.0.0/16",
            // IPv4 before IPv6.
            "::/0",
            "::1/128",
            "2001:db8::/32",
        ];
        for (i, a) in sorted.iter().enumerate() {
            for (j, b) in sorted.iter().enumerate() {
                assert_eq!(compare_nets(&net(a), &net(b)), i.cmp(&j), "{a} vs {b}");
            }
        }
        // An unmasked address sorts after the masked one with its prefix.
        assert_eq!(
            compare_nets(&net("10.1.0.0/8"), &net("10.0.0.0/8")),
            Ordering::Greater
        );
        assert_eq!(
            compare_nets(&net("10.1.0.0/8"), &net("10.0.0.0/16")),
            Ordering::Less
        );
    }
}
