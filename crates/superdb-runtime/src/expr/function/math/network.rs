//! Network functions (Go's `runtime/expr/function` `networkof.go` and
//! `cidrmatch.go`).

use std::net::IpAddr;
use std::sync::Arc;

use superdb_vector::scode::{Addr, Prefix};
use superdb_vector::types::{Field, Type};
use superdb_vector::{
    Any, Bool, Combiner, Const, Error as ErrorVec, Kind, Net, Record, combine, int_value, ip_value,
    net_value, pick, uint_value, under,
};

use crate::context::Context;
use crate::expr::coerce::{is_integer, is_signed};
use crate::expr::function::{Function, under_all};
use crate::expr::predicatewalk::PredicateWalk;
use crate::expr::{CATCH_ALL, catch_first};

/// Go's `NetworkOf`.
pub struct NetworkOf {
    rctx: Arc<Context>,
}

impl NetworkOf {
    pub(super) fn new(rctx: &Arc<Context>) -> NetworkOf {
        NetworkOf { rctx: rctx.clone() }
    }

    fn sctx(&self) -> &superdb::Context {
        &self.rctx.sctx
    }

    /// Go's `singleIP`: the classful network of each IPv4 address.
    fn single_ip(&self, vec: &Any) -> Any {
        if let Any::Const(_) = vec {
            let ip = ip_value(vec, 0);
            return match ip {
                Some(IpAddr::V4(a)) => {
                    let net = masked(IpAddr::V4(a), bits_from_ip(a.octets()));
                    Const::new_net(net, vec.len()).into()
                }
                _ => err_not_ip4(self.sctx(), vec),
            };
        }
        // Go keeps a dict a dict; the values are the same.
        let mut nets = Vec::new();
        let mut errs = Vec::new();
        for i in 0..vec.len() {
            match ip_value(vec, i) {
                Some(IpAddr::V4(a)) => nets.push(masked(IpAddr::V4(a), bits_from_ip(a.octets()))),
                _ => errs.push(i),
            }
        }
        let nets: Any = Net::new(nets).into();
        if !errs.is_empty() {
            return combine(&nets, &errs, err_not_ip4(self.sctx(), &pick(vec, &errs)));
        }
        nets
    }

    /// Go's `ipMask`: the networks of addresses and masks.
    fn ip_mask(&self, ipvec: &Any, maskvec: &Any) -> Any {
        let mut nets = Vec::new();
        let mut errs_len = Vec::new();
        let mut errs_cont = Vec::new();
        for i in 0..ipvec.len() {
            let ip = ip_value(ipvec, i);
            let mask = ip_value(maskvec, i);
            if bit_len(&mask) != bit_len(&ip) {
                errs_len.push(i);
                continue;
            }
            let (Some(ip), Some(mask)) = (ip, mask) else {
                // Go's zero addresses, which no vector holds.
                errs_len.push(i);
                continue;
            };
            let bits = leading_ones(&octets(&mask));
            if masked(mask, bits).0 != mask {
                errs_cont.push(i);
                continue;
            }
            nets.push(masked(ip, bits));
        }
        let mut b = Combiner::new(Net::new(nets).into());
        let m = address_and_mask(self.sctx(), ipvec, maskvec);
        b.wrapped_error(
            self.sctx(),
            errs_len,
            "network_of: address and mask have different lengths",
            &m,
        );
        b.wrapped_error(
            self.sctx(),
            errs_cont,
            "network_of: mask is non-contiguous",
            maskvec,
        );
        b.result()
    }

    /// Go's `intMask`: the networks of addresses and bit counts.
    fn int_mask(&self, ipvec: &Any, maskvec: &Any) -> Any {
        let signed = is_signed(maskvec.typ().id());
        // Go reads an unsigned mask with IntValue when it's a constant,
        // which panics; it's read as unsigned here as elsewhere.
        let bits_at = |i| {
            if signed {
                int_value(maskvec, i)
            } else {
                i64::try_from(uint_value(maskvec, i)).unwrap_or(i64::MAX)
            }
        };
        if let (Any::Const(_), Any::Const(_)) = (maskvec, ipvec) {
            let ip = ip_value(ipvec, 0);
            return match prefix_from(ip, bits_at(0)) {
                Some(net) => Const::new_net(net, ipvec.len()).into(),
                None => {
                    let vec = address_and_mask(self.sctx(), ipvec, maskvec);
                    ErrorVec::new_wrapped(
                        self.sctx(),
                        "network_of: CIDR bit count out of range",
                        &vec,
                    )
                    .into()
                }
            };
        }
        // Go keeps a dict of addresses with a constant mask a dict; the
        // values are the same.
        let mut nets = Vec::new();
        let mut errs = Vec::new();
        for i in 0..ipvec.len() {
            match prefix_from(ip_value(ipvec, i), bits_at(i)) {
                Some(net) => nets.push(net),
                None => errs.push(i),
            }
        }
        let out: Any = Net::new(nets).into();
        if !errs.is_empty() {
            let m = pick(&address_and_mask(self.sctx(), ipvec, maskvec), &errs);
            let err =
                ErrorVec::new_wrapped(self.sctx(), "network_of: CIDR bit count out of range", &m);
            return combine(&out, &errs, err.into());
        }
        out
    }
}

impl Function for NetworkOf {
    fn call(&mut self, args: &[Any]) -> Any {
        let args = under_all(args);
        let ipvec = &args[0];
        if ipvec.typ().id() != Type::IP.id() || ipvec.kind() != Kind::Ip {
            return ErrorVec::new_wrapped(self.sctx(), "network_of: not an IP", ipvec).into();
        }
        if args.len() == 1 {
            return self.single_ip(ipvec);
        }
        let maskvec = &args[1];
        let id = maskvec.typ().id();
        if id == Type::IP.id() && maskvec.kind() == Kind::Ip {
            return self.ip_mask(ipvec, maskvec);
        }
        if is_integer(id) && matches!(maskvec.kind(), Kind::Int | Kind::Uint) {
            return self.int_mask(ipvec, maskvec);
        }
        ErrorVec::new_wrapped(self.sctx(), "network_of: bad arg for CIDR mask", maskvec).into()
    }
}

/// Go's `bitsFromIP`: the bit count of the class of an IPv4 address.
fn bits_from_ip(b: [u8; 4]) -> u8 {
    match b[0] {
        0..0x80 => 8,
        0x80..0xc0 => 16,
        _ => 24,
    }
}

/// Go's `netip.Addr.BitLen`.
fn bit_len(a: &Addr) -> u32 {
    match a {
        Some(IpAddr::V4(_)) => 32,
        Some(IpAddr::V6(_)) => 128,
        None => 0,
    }
}

fn octets(a: &IpAddr) -> Vec<u8> {
    match a {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    }
}

/// Go's `super.LeadingOnes`.
fn leading_ones(b: &[u8]) -> u8 {
    let mut n = 0;
    for &x in b {
        n += x.leading_ones() as u8;
        if x != 0xff {
            break;
        }
    }
    n
}

/// Go's `netip.PrefixFrom(ip, bits).Masked()` for a valid bit count.
fn masked(ip: IpAddr, bits: u8) -> Prefix {
    let addr = match ip {
        IpAddr::V4(a) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(bits)).unwrap_or(0);
            IpAddr::V4((u32::from(a) & mask).into())
        }
        IpAddr::V6(a) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(bits)).unwrap_or(0);
            IpAddr::V6((u128::from(a) & mask).into())
        }
    };
    (addr, bits)
}

/// Go's `netip.PrefixFrom(ip, bits).Masked()`, or `None` if `bits` is out
/// of range for `ip` (Go's invalid prefix, whose `Bits` is -1).
fn prefix_from(ip: Addr, bits: i64) -> Option<Prefix> {
    let ip = ip?;
    let bits = u8::try_from(bits).ok()?;
    if u32::from(bits) > bit_len(&Some(ip)) {
        return None;
    }
    Some(masked(ip, bits))
}

fn err_not_ip4(sctx: &superdb::Context, vec: &Any) -> Any {
    ErrorVec::new_wrapped(sctx, "network_of: not an IPv4 address", vec).into()
}

/// Go's `addressAndMask`: records `{address,mask}` of the values of
/// `address` and `mask`.
fn address_and_mask(sctx: &superdb::Context, address: &Any, mask: &Any) -> Any {
    let typ = sctx.must_lookup_type_record(vec![
        Field::new("address", address.typ()),
        Field::new("mask", mask.typ()),
    ]);
    Record::new(typ, vec![address.clone(), mask.clone()], address.len()).into()
}

/// Go's `CIDRMatch`.
pub struct CidrMatch {
    rctx: Arc<Context>,
    pw: PredicateWalk,
}

impl CidrMatch {
    pub(super) fn new(rctx: &Arc<Context>) -> CidrMatch {
        CidrMatch {
            rctx: rctx.clone(),
            pw: PredicateWalk::new(&rctx.sctx, cidr_match),
        }
    }
}

impl Function for CidrMatch {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        if let Some(vec) = catch_first(sctx, CATCH_ALL, args, "cidr_match") {
            return vec;
        }
        if args[0].typ().id() != Type::NET.id() || args[0].kind() != Kind::Net {
            return ErrorVec::new_wrapped(sctx, "cidr_match: not a net", &args[0]).into();
        }
        self.pw.eval(&args[0], &args[1])
    }
}

/// Go's `cidrMatch`.
fn cidr_match(vecs: &[Any]) -> Any {
    let (net_vec, val_vec) = (under(&vecs[0]), under(&vecs[1]));
    if val_vec.typ().id() != Type::IP.id() || val_vec.kind() != Kind::Ip {
        return Const::new_bool(false, val_vec.len()).into();
    }
    let mut out = Bool::new_false(val_vec.len());
    for i in 0..net_vec.len() {
        let net = net_value(net_vec, i);
        if contains(&net, &ip_value(val_vec, i)) {
            out.bits.set(i);
        }
    }
    out.into()
}

/// Go's `netip.Prefix.Contains`.
pub(crate) fn contains(net: &Prefix, ip: &Addr) -> bool {
    let Some(ip) = ip else { return false };
    match (net.0, ip) {
        (IpAddr::V4(_), IpAddr::V4(_)) | (IpAddr::V6(_), IpAddr::V6(_)) => {
            masked(*ip, net.1).0 == masked(net.0, net.1).0
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use superdb_vector::types::Type;
    use superdb_vector::{Any, Named};

    use super::super::testing::*;

    #[test]
    fn network_of() {
        let r = rctx();
        let v = vec_of(&r, &["10.1.2.3", "192.168.1.1", "::1", "172.16.5.4"]);
        assert_eq!(
            call(&r, "network_of", vec![v.clone()]),
            [
                "10.0.0.0/8",
                "192.168.1.0/24",
                "error({message:\"network_of: not an IPv4 address\",on:::1})",
                "172.16.0.0/16"
            ]
        );
        let m = vec_of(&r, &["8::uint8", "40::uint8", "-1", "255.255.0.0"]);
        assert_eq!(
            call(&r, "network_of", vec![v.clone(), m]),
            [
                "10.0.0.0/8",
                "error({message:\"network_of: CIDR bit count out of range\",on:{address:192.168.1.1,mask:40::uint8}})",
                "error({message:\"network_of: CIDR bit count out of range\",on:{address:::1,mask:-1}})",
                "172.16.0.0/16"
            ]
        );
        let c = const_of(&r, "16::uint8", 4);
        assert_eq!(
            call(&r, "network_of", vec![v.clone(), c]),
            ["10.1.0.0/16", "192.168.0.0/16", "::/16", "172.16.0.0/16"]
        );
        let c = const_of(&r, "1.2.3.4", 2);
        assert_eq!(
            call(
                &r,
                "network_of",
                vec![c.clone(), const_of(&r, "8::uint8", 2)]
            ),
            ["1.0.0.0/8", "1.0.0.0/8"]
        );
        assert_eq!(
            call(&r, "network_of", vec![c, const_of(&r, "33", 2)]),
            [
                "error({message:\"network_of: CIDR bit count out of range\",on:{address:1.2.3.4,mask:33}})",
                "error({message:\"network_of: CIDR bit count out of range\",on:{address:1.2.3.4,mask:33}})"
            ]
        );
        let m = vec_of(&r, &["255.0.0.0", "255.0.255.0", "ffff::", "ffff::"]);
        assert_eq!(
            call(&r, "network_of", vec![v, m]),
            [
                "10.0.0.0/8",
                "error({message:\"network_of: mask is non-contiguous\",on:255.0.255.0})",
                "::/16",
                "error({message:\"network_of: address and mask have different lengths\",on:{address:172.16.5.4,mask:ffff::}})"
            ]
        );
        assert_eq!(
            call(&r, "network_of", vec![vec_of(&r, &["null", "\"x\""])]),
            [
                "error({message:\"network_of: not an IP\",on:null})",
                "error({message:\"network_of: not an IP\",on:\"x\"})"
            ]
        );
    }

    #[test]
    fn cidr_match() {
        let r = rctx();
        let n = const_of(&r, "10.0.0.0/8", 5);
        let v = vec_of(
            &r,
            &[
                "10.1.2.3",
                "11.1.2.3",
                "[1.1.1.1,10.0.0.1]",
                "{a:{b:10.9.9.9}}",
                "\"x\"",
            ],
        );
        assert_eq!(
            call(&r, "cidr_match", vec![n.clone(), v]),
            ["true", "false", "true", "true", "false"]
        );
        let v = const_of(&r, "map{\"a\":[10.0.0.1]}", 5);
        assert_eq!(call(&r, "cidr_match", vec![n.clone(), v]), ["true"; 5]);
        let v = vec_of(&r, &["[null,1.1.1.1]", "[]", "error(10.0.0.1)", "null"]);
        assert_eq!(
            call(&r, "cidr_match", vec![const_of(&r, "10.0.0.0/8", 4), v]),
            [
                "false",
                "false",
                "error({message:\"cidr_match: error value encountered\",on:error(10.0.0.1)})",
                "null"
            ]
        );
        // Go panics on a net of a named type.
        let nt = r.sctx.lookup_type_named("nt", &Type::NET).unwrap();
        let n: Any = Named::new(nt, vec_of(&r, &["10.0.0.0/8"])).into();
        assert_eq!(
            call(&r, "cidr_match", vec![n, vec_of(&r, &["10.1.1.1"])]),
            ["true"]
        );
        assert_eq!(
            call(
                &r,
                "cidr_match",
                vec![const_of(&r, "1", 1), vec_of(&r, &["1.1.1.1"])]
            ),
            ["error({message:\"cidr_match: not a net\",on:1})"]
        );
    }
}
