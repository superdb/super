//! The proxy of a request, chosen as Go's `http.ProxyFromEnvironment`
//! chooses it (`golang.org/x/net/http/httpproxy`): `HTTP_PROXY` for an
//! http URL and `HTTPS_PROXY` for an https one (or their lowercase
//! forms), except for localhost, loopback addresses and the hosts
//! `NO_PROXY` lists.  The environment is read once, as Go reads it.

use std::net::IpAddr;
use std::sync::OnceLock;

/// Go's `httpproxy.config`.
#[derive(Default)]
struct Config {
    http: Option<String>,
    https: Option<String>,
    cgi: bool,
    /// `NO_PROXY` is "*".
    all: bool,
    ips: Vec<IpMatch>,
    domains: Vec<DomainMatch>,
}

enum IpMatch {
    Cidr(IpAddr, u8),
    Ip(IpAddr, String),
}

struct DomainMatch {
    /// With a leading '.'.
    host: String,
    port: String,
    match_host: bool,
}

fn env_any(names: [&str; 2]) -> String {
    names
        .iter()
        .find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty()))
        .unwrap_or_default()
}

/// Go's `parseProxy`: the proxy URL, with "http://" in front of one
/// without a scheme.
fn parse_proxy(p: &str) -> Option<String> {
    if p.is_empty() {
        return None;
    }
    match superdb_sio::uri::Url::parse(p) {
        Ok(u) if !u.scheme().is_empty() && !u.host().is_empty() => Some(p.to_string()),
        _ => superdb_sio::uri::Url::parse(&format!("http://{p}"))
            .ok()
            .map(|_| format!("http://{p}")),
    }
}

/// Go's `net.SplitHostPort`, leniently: the host (without brackets) and
/// port of `s`, if it has a port.
fn split_host_port(s: &str) -> Option<(String, String)> {
    if let Some(rest) = s.strip_prefix('[') {
        let (h, p) = rest.split_once("]:")?;
        return Some((h.to_string(), p.to_string()));
    }
    let (h, p) = s.rsplit_once(':')?;
    if h.contains(':') {
        return None;
    }
    Some((h.to_string(), p.to_string()))
}

fn parse_cidr(s: &str) -> Option<(IpAddr, u8)> {
    let (ip, bits) = s.split_once('/')?;
    let ip: IpAddr = ip.parse().ok()?;
    let bits: u8 = bits.parse().ok()?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    (bits <= max).then_some((ip, bits))
}

fn in_cidr(ip: IpAddr, net: IpAddr, bits: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let mask = if bits == 0 {
                0
            } else {
                u32::MAX << (32 - bits)
            };
            u32::from(a) & mask == u32::from(b) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let mask = if bits == 0 {
                0
            } else {
                u128::MAX << (128 - bits)
            };
            u128::from(a) & mask == u128::from(b) & mask
        }
        _ => false,
    }
}

impl Config {
    /// Go's `FromEnvironment` and `init`.
    fn from_env() -> Config {
        Config::new(
            &env_any(["HTTP_PROXY", "http_proxy"]),
            &env_any(["HTTPS_PROXY", "https_proxy"]),
            &env_any(["NO_PROXY", "no_proxy"]),
            std::env::var_os("REQUEST_METHOD").is_some_and(|v| !v.is_empty()),
        )
    }

    /// Go's `init` of a config with these variables.
    fn new(http: &str, https: &str, no_proxy: &str, cgi: bool) -> Config {
        let mut c = Config {
            http: parse_proxy(http),
            https: parse_proxy(https),
            cgi,
            ..Config::default()
        };
        for p in no_proxy.split(',') {
            let p = p.trim().to_ascii_lowercase();
            if p.is_empty() {
                continue;
            }
            if p == "*" {
                c.all = true;
                return c;
            }
            if let Some((ip, bits)) = parse_cidr(&p) {
                c.ips.push(IpMatch::Cidr(ip, bits));
                continue;
            }
            let (host, port) = split_host_port(&p).unwrap_or((p.clone(), String::new()));
            if host.is_empty() {
                continue;
            }
            if let Ok(ip) = host.parse::<IpAddr>() {
                c.ips.push(IpMatch::Ip(ip, port));
                continue;
            }
            let host = host.strip_prefix('*').unwrap_or(&host).to_string();
            let (host, match_host) = match host.starts_with('.') {
                true => (host, false),
                false => (format!(".{host}"), true),
            };
            c.domains.push(DomainMatch {
                host,
                port,
                match_host,
            });
        }
        c
    }

    /// Go's `useProxy` for the host and port of a request.
    fn use_proxy(&self, host: &str, port: &str) -> bool {
        if host == "localhost" {
            return false;
        }
        let ip = host.parse::<IpAddr>().ok();
        if ip.is_some_and(|ip| ip.is_loopback()) {
            return false;
        }
        if self.all {
            return false;
        }
        let host = host.trim().to_ascii_lowercase();
        if let Some(ip) = ip {
            for m in &self.ips {
                let hit = match m {
                    IpMatch::Cidr(net, bits) => in_cidr(ip, *net, *bits),
                    IpMatch::Ip(mip, mport) => *mip == ip && (mport.is_empty() || mport == port),
                };
                if hit {
                    return false;
                }
            }
            return true;
        }
        for m in &self.domains {
            if (host.ends_with(&m.host) || (m.match_host && host == m.host[1..]))
                && (m.port.is_empty() || m.port == port)
            {
                return false;
            }
        }
        true
    }

    fn proxy_for(&self, scheme: &str, host: &str, port: &str) -> Result<Option<String>, String> {
        let proxy = match scheme {
            "https" => &self.https,
            "http" => {
                if self.http.is_some() && self.cgi {
                    return Err("refusing to use HTTP_PROXY value in CGI environment; see golang.org/s/cgihttpproxy".into());
                }
                &self.http
            }
            _ => &None,
        };
        Ok(proxy.clone().filter(|_| self.use_proxy(host, port)))
    }
}

/// The proxy for a request to `host` (without brackets) and `port` (the
/// scheme's default if empty) over `scheme`, or `None` for none.
pub(super) fn proxy_for(scheme: &str, host: &str, port: &str) -> Result<Option<String>, String> {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    let port = match (port, scheme) {
        ("", "https") => "443",
        ("", _) => "80",
        (p, _) => p,
    };
    CONFIG
        .get_or_init(Config::from_env)
        .proxy_for(scheme, host, port)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(no_proxy: &str) -> Config {
        Config::new("proxy:1", "http://proxy:2", no_proxy, false)
    }

    #[test]
    fn go_proxy_choice() {
        let c = config("foo.com, .bar.com, *.baz.com:8080, 10.0.0.0/8, 192.168.1.1, [::2]:99");
        let p = |s: &str, h: &str, port: &str| c.proxy_for(s, h, port).unwrap();
        assert_eq!(p("http", "x.org", "80").as_deref(), Some("http://proxy:1"));
        assert_eq!(
            p("https", "x.org", "443").as_deref(),
            Some("http://proxy:2")
        );
        assert_eq!(p("http", "localhost", "80"), None);
        assert_eq!(p("http", "127.0.0.5", "80"), None);
        assert_eq!(p("http", "::1", "80"), None);
        assert_eq!(p("http", "foo.com", "80"), None);
        assert_eq!(p("http", "a.foo.com", "80"), None);
        assert!(p("http", "afoo.com", "80").is_some());
        assert!(p("http", "bar.com", "80").is_some());
        assert_eq!(p("http", "a.bar.com", "80"), None);
        assert_eq!(p("http", "a.baz.com", "8080"), None);
        assert!(p("http", "a.baz.com", "80").is_some());
        assert_eq!(p("http", "10.1.2.3", "80"), None);
        assert!(p("http", "11.1.2.3", "80").is_some());
        assert_eq!(p("http", "192.168.1.1", "80"), None);
        assert_eq!(p("http", "::2", "99"), None);
        assert!(p("http", "::2", "98").is_some());
        assert!(p("ftp", "x.org", "80").is_none());
        assert_eq!(config("*").proxy_for("http", "x.org", "80").unwrap(), None);
        let cgi = Config::new("proxy:1", "http://proxy:2", "", true);
        assert!(cgi.proxy_for("http", "x.org", "80").is_err());
        assert!(cgi.proxy_for("https", "x.org", "443").unwrap().is_some());
    }
}
