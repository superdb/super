//! The S3 engine's choice of proxy for a request, as Go's
//! `http.ProxyFromEnvironment` (golang.org/x/net/http/httpproxy) makes it.

use std::net::IpAddr;

/// The proxies of `HTTP_PROXY` and `HTTPS_PROXY` (or `http_proxy` and
/// `https_proxy`), and the hosts of `NO_PROXY` (or `no_proxy`) to reach
/// directly.
#[derive(Clone, Debug, Default)]
pub(crate) struct Proxies {
    http: Option<String>,
    https: Option<String>,
    no_proxy: Vec<Match>,
    all_direct: bool,
}

/// A `NO_PROXY` entry.
#[derive(Clone, Debug)]
enum Match {
    /// An address, and a port if it has one.
    Ip(IpAddr, Option<String>),
    /// An address prefix.
    Cidr(IpAddr, u8),
    /// A domain with a leading `.`; `exact` if it also matches without
    /// one (it had no leading `.`).
    Domain(String, bool, Option<String>),
}

impl Proxies {
    /// From the environment, as Go's `httpproxy.FromEnvironment`: the
    /// uppercase variable first, then the lowercase one.  In a CGI
    /// program (`REQUEST_METHOD` set) `HTTP_PROXY` isn't used (Go fails
    /// such requests; here they go direct).
    pub(crate) fn from_env() -> Proxies {
        let var = |names: [&str; 2]| {
            names
                .iter()
                .find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty()))
        };
        let cgi = std::env::var_os("REQUEST_METHOD").is_some_and(|v| !v.is_empty());
        Proxies::new(
            var(["HTTP_PROXY", "http_proxy"]).filter(|_| !cgi),
            var(["HTTPS_PROXY", "https_proxy"]),
            &var(["NO_PROXY", "no_proxy"]).unwrap_or_default(),
        )
    }

    /// From the proxy of each scheme and a `NO_PROXY` list.
    pub(crate) fn new(http: Option<String>, https: Option<String>, no_proxy: &str) -> Proxies {
        let mut p = Proxies {
            http: http.map(|v| with_scheme(&v)),
            https: https.map(|v| with_scheme(&v)),
            ..Default::default()
        };
        for e in no_proxy.split(',') {
            let e = e.trim().to_ascii_lowercase();
            if e.is_empty() {
                continue;
            }
            if e == "*" {
                p.all_direct = true;
                p.no_proxy.clear();
                break;
            }
            if let Some((ip, bits)) = e.split_once('/') {
                if let (Ok(ip), Ok(bits)) = (ip.parse::<IpAddr>(), bits.parse::<u8>())
                    && bits <= if ip.is_ipv4() { 32 } else { 128 }
                {
                    p.no_proxy.push(Match::Cidr(ip, bits));
                }
                continue;
            }
            let (host, port) = split_host_port(&e)
                .map(|(h, p)| (h.to_string(), Some(p.to_string())))
                .unwrap_or((e.clone(), None));
            let host = host
                .strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .map(str::to_string)
                .unwrap_or(host);
            if host.is_empty() {
                continue;
            }
            if let Ok(ip) = host.parse::<IpAddr>() {
                p.no_proxy.push(Match::Ip(ip, port));
                continue;
            }
            let host = host
                .strip_prefix('*')
                .map(str::to_string)
                .filter(|h| h.starts_with('.'))
                .unwrap_or(host);
            let (domain, exact) = match host.strip_prefix('.') {
                Some(_) => (host.clone(), false),
                None => (format!(".{host}"), true),
            };
            p.no_proxy.push(Match::Domain(domain, exact, port));
        }
        p
    }

    /// Every proxy a request can go through.
    pub(crate) fn all(&self) -> impl Iterator<Item = &str> {
        self.http.iter().chain(&self.https).map(String::as_str)
    }

    /// The proxy for a request to `uri`, if any.
    pub(crate) fn for_uri(&self, uri: &http::Uri) -> Option<&str> {
        let (proxy, default_port) = match uri.scheme_str() {
            Some("https") => (self.https.as_deref()?, "443"),
            Some("http") => (self.http.as_deref()?, "80"),
            _ => return None,
        };
        let host = uri.host()?;
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host)
            .to_ascii_lowercase();
        let port = uri
            .port_u16()
            .map_or(default_port.to_string(), |p| p.to_string());
        self.use_proxy(&host, &port).then_some(proxy)
    }

    /// Go's `useProxy`.
    fn use_proxy(&self, host: &str, port: &str) -> bool {
        if host == "localhost" {
            return false;
        }
        let ip = host.parse::<IpAddr>().ok();
        if ip.is_some_and(|ip| ip.is_loopback()) {
            return false;
        }
        if self.all_direct {
            return false;
        }
        let port_ok = |p: &Option<String>| p.as_deref().is_none_or(|p| p == port);
        !self.no_proxy.iter().any(|m| match (m, ip) {
            (Match::Ip(a, p), Some(ip)) => *a == ip && port_ok(p),
            (Match::Cidr(net, bits), Some(ip)) => in_cidr(ip, *net, *bits),
            (Match::Domain(d, exact, p), None) => {
                (host.ends_with(d.as_str()) || *exact && host == &d[1..]) && port_ok(p)
            }
            _ => false,
        })
    }
}

/// Go's `parseProxy`: a value with no scheme is an `http://` proxy.
fn with_scheme(v: &str) -> String {
    if v.contains("://") {
        v.to_string()
    } else {
        format!("http://{v}")
    }
}

/// `host:port` split as Go's `net.SplitHostPort` does for an entry
/// (`[v6]:port` or a host with one `:`), or `None`.
fn split_host_port(s: &str) -> Option<(&str, &str)> {
    if let Some(rest) = s.strip_prefix('[') {
        let (h, p) = rest.split_once("]:")?;
        return Some((h, p)).filter(|(_, p)| !p.is_empty());
    }
    let (h, p) = s.rsplit_once(':')?;
    (!h.contains(':') && !p.is_empty()).then_some((h, p))
}

fn in_cidr(ip: IpAddr, net: IpAddr, bits: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) => {
            let mask = u32::MAX.checked_shl(32 - bits as u32).unwrap_or(0);
            u32::from(a) & mask == u32::from(n) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(n)) => {
            let mask = u128::MAX.checked_shl(128 - bits as u32).unwrap_or(0);
            u128::from(a) & mask == u128::from(n) & mask
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick<'a>(p: &'a Proxies, uri: &str) -> Option<&'a str> {
        p.for_uri(&uri.parse().unwrap())
    }

    /// The cases of Go's httpproxy tests that apply.
    #[test]
    fn proxies_as_go() {
        let p = Proxies::new(Some("hp:8080".into()), Some("https://sp".into()), "");
        // By the request's scheme.
        assert_eq!(pick(&p, "http://s3.example.com/b"), Some("http://hp:8080"));
        assert_eq!(pick(&p, "https://s3.example.com/b"), Some("https://sp"));
        // Loopback and localhost are always direct.
        for u in [
            "http://127.0.0.1:9000/b",
            "http://127.1.2.3/",
            "http://[::1]:9000/",
            "http://localhost:9000/",
            "https://localhost/",
        ] {
            assert_eq!(pick(&p, u), None, "{u}");
        }
        // Only one scheme's proxy.
        let only_http = Proxies::new(Some("hp".into()), None, "");
        assert_eq!(pick(&only_http, "https://s3.example.com/"), None);
        let only_https = Proxies::new(None, Some("sp".into()), "");
        assert_eq!(pick(&only_https, "http://s3.example.com/"), None);

        let p = Proxies::new(
            Some("hp".into()),
            Some("sp".into()),
            "foo.com, .bar.org, *.baz.net, 10.0.0.0/8, 192.168.1.5, [2001:db8::1]:9000, qux.io:9000",
        );
        let direct = [
            "https://foo.com/",
            "https://x.foo.com/",
            "https://x.bar.org/",
            "https://x.baz.net/",
            "http://10.1.2.3/",
            "http://192.168.1.5:9000/",
            "http://[2001:db8::1]:9000/",
            "http://qux.io:9000/",
            "https://FOO.COM/",
        ];
        for u in direct {
            assert_eq!(pick(&p, u), None, "{u}");
        }
        let proxied = [
            "https://bar.org/",
            "https://baz.net/",
            "https://xfoo.com/",
            "http://11.1.2.3/",
            "http://192.168.1.6/",
            "http://[2001:db8::1]:9001/",
            "http://qux.io/",
            "https://s3.amazonaws.com/",
        ];
        for u in proxied {
            assert!(pick(&p, u).is_some(), "{u}");
        }
        // "*" is everything.
        let all = Proxies::new(Some("hp".into()), Some("sp".into()), "a.com,*");
        assert_eq!(pick(&all, "https://s3.amazonaws.com/"), None);
        // None at all.
        assert_eq!(pick(&Proxies::default(), "https://s3.amazonaws.com/"), None);
    }
}
