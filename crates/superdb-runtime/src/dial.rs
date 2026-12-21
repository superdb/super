//! Go's dialer's checks of a host and port before it connects (from
//! `net.Dialer` and its resolver), shared by the service client and the
//! HTTP inputs so that both refuse what Go refuses without connecting.

/// The error Go's dialer gives for `host` and `port` (empty if none)
/// before it connects, if any: a port out of range, or a host that's
/// neither an IP address nor a domain name as Go's resolver judges one
/// ([`is_domain_name`]), e.g., `0`, `127.1`, `127.0.0.1.`, `1..2` or
/// `-1`, which the system resolver might read as an IPv4 address and
/// connect to.  A host that inet_aton(3) reads as hexadecimal
/// (`0x7f.1`), which Go looks up in DNS, is refused too (see "client:
/// the address in a connection error" in port/DIVERGENCES.md).  An empty
/// host is the local system, as in Go.  `host` has no IPv6 brackets.
pub fn dial_error(host: &str, port: &str) -> Option<String> {
    if !port.is_empty() && port.parse::<u16>().is_err() {
        return Some(format!("dial tcp: address {port}: invalid port"));
    }
    if !host.is_empty()
        && host.parse::<std::net::IpAddr>().is_err()
        && (!is_domain_name(host) || is_inet_aton(host))
    {
        return Some(format!("dial tcp: lookup {host}: no such host"));
    }
    None
}

/// Go's `isDomainName` (net/dnsclient.go): whether `s` is a domain name
/// Go's resolver will look up.  A name of only digits and dots isn't.
pub fn is_domain_name(s: &str) -> bool {
    if s == "." {
        return true;
    }
    let b = s.as_bytes();
    let l = b.len();
    if l == 0 || l > 254 || l == 254 && b[l - 1] != b'.' {
        return false;
    }
    let mut last = b'.';
    let mut non_numeric = false;
    let mut partlen = 0;
    for &c in b {
        match c {
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                non_numeric = true;
                partlen += 1;
            }
            b'0'..=b'9' => partlen += 1,
            b'-' => {
                if last == b'.' {
                    return false;
                }
                partlen += 1;
                non_numeric = true;
            }
            b'.' => {
                if last == b'.' || last == b'-' || partlen > 63 || partlen == 0 {
                    return false;
                }
                partlen = 0;
            }
            _ => return false,
        }
        last = c;
    }
    last != b'-' && partlen <= 63 && non_numeric
}

/// Whether `host` is a numeric IPv4 address as inet_aton(3) reads it,
/// with 1 to 4 parts of decimal, octal (`0` first), or hexadecimal (`0x`
/// first) numbers.
pub fn is_inet_aton(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() <= 4
        && parts.iter().all(|p| {
            let digits = p.strip_prefix("0x").or_else(|| p.strip_prefix("0X"));
            match digits {
                Some(h) => h.bytes().all(|b| b.is_ascii_hexdigit()),
                None => !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()),
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dial_errors() {
        for host in [
            "0",
            "127.1",
            "2130706433",
            "0x7f.1",
            "127.0.0.1.",
            "1.2.3.4.",
            "1.2.3.4.5",
            "1..2",
            "1.",
            "-1",
            "a_b.-x",
        ] {
            assert_eq!(
                dial_error(host, "1"),
                Some(format!("dial tcp: lookup {host}: no such host"))
            );
        }
        for (host, port) in [
            ("127.0.0.1", "1"),
            ("localhost", ""),
            ("::1", "1"),
            ("0.0.0.0", "1"),
            ("", "1"),
            ("localhost.", "1"),
            ("a_b.c-d", "1"),
        ] {
            assert_eq!(dial_error(host, port), None, "{host}");
        }
        assert_eq!(
            dial_error("h", "65536").as_deref(),
            Some("dial tcp: address 65536: invalid port")
        );
        assert!(is_domain_name("."));
        assert!(is_domain_name("x.example."));
        assert!(!is_domain_name(&"a".repeat(64)));
        assert!(!is_domain_name("a-"));
        assert!(!is_domain_name("a b"));
        assert!(!is_inet_aton("0x7f.1.example"));
        assert!(!is_inet_aton("1.2.3.4.5"));
        assert!(!is_inet_aton("a"));
    }
}
