//! Go's `url.Parse`, `URL.String` and `URL.JoinPath` (Go 1.27's
//! `net/url`), for the URIs Go's storage parses, with the IP literal
//! check from `net/netip` (`ParseAddr`) that host parsing uses.
//!
//! Parsing fails as Go's does, with Go's messages (e.g., `parse
//! "http://h:abc/x": invalid port ":abc" after host`), and a parsed URL
//! prints as Go's does.  Decoded parts are bytes, since a percent escape
//! can decode to bytes that aren't UTF-8.

use std::fmt;

use crate::util::go_quote;

/// Go's URL encoding modes (its `encoding`), which say which bytes a part
/// of a URL may hold unescaped.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Path,
    Host,
    Zone,
    UserPassword,
    Fragment,
}

/// Go's `shouldEscape`: whether `c` must be escaped in a part of mode
/// `mode`.
fn should_escape(c: u8, mode: Mode) -> bool {
    if c.is_ascii_alphanumeric() {
        return false;
    }
    if (mode == Mode::Host || mode == Mode::Zone)
        && matches!(
            c,
            b'!' | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'['
                | b']'
                | b'<'
                | b'>'
                | b'"'
        )
    {
        return false;
    }
    match c {
        b'-' | b'_' | b'.' | b'~' => return false,
        b'$' | b'&' | b'+' | b',' | b'/' | b':' | b';' | b'=' | b'?' | b'@' => match mode {
            Mode::Path => return c == b'?',
            Mode::UserPassword => return matches!(c, b'@' | b'/' | b'?' | b':'),
            Mode::Fragment => return false,
            Mode::Host | Mode::Zone => {}
        },
        _ => {}
    }
    !(mode == Mode::Fragment && matches!(c, b'!' | b'(' | b')' | b'*'))
}

/// Go's `ishex`.
fn hex_value(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// Go's `unescape`: decodes `%XX` escapes, failing as Go does on a
/// malformed escape or, in a host, on a byte a host can't hold.
fn unescape(s: &str, mode: Mode) -> Result<Vec<u8>, String> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let (h, l) = match (
                b.get(i + 1).and_then(|&c| hex_value(c)),
                b.get(i + 2).and_then(|&c| hex_value(c)),
            ) {
                (Some(h), Some(l)) => (h, l),
                _ => {
                    let end = (i + 3).min(b.len());
                    return Err(format!("invalid URL escape {}", go_quote(&b[i..end])));
                }
            };
            let esc = &b[i..i + 3];
            if mode == Mode::Host && h < 8 && esc != b"%25" {
                return Err(format!("invalid URL escape {}", go_quote(esc)));
            }
            if mode == Mode::Zone {
                let v = h << 4 | l;
                if esc != b"%25" && v != b' ' && should_escape(v, Mode::Host) {
                    return Err(format!("invalid URL escape {}", go_quote(esc)));
                }
            }
            i += 3;
        } else {
            if (mode == Mode::Host || mode == Mode::Zone)
                && b[i] < 0x80
                && should_escape(b[i], mode)
            {
                return Err(format!(
                    "invalid character {} in host name",
                    go_quote(&b[i..i + 1])
                ));
            }
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            out.push(hex_value(b[i + 1]).unwrap() << 4 | hex_value(b[i + 2]).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Ok(out)
}

/// Go's `escape`: `%XX` (upper-case hex) for each byte that needs it.
fn escape(b: &[u8], mode: Mode) -> String {
    let mut out = String::with_capacity(b.len());
    for &c in b {
        if should_escape(c, mode) {
            out.push_str(&format!("%{c:02X}"));
        } else {
            out.push(c as char);
        }
    }
    out
}

/// Go's `validEncoded`: whether `s` has no byte that needs escaping in
/// mode `mode`, counting the sub-delimiters, `[`, `]` and `%` as fine.
fn valid_encoded(s: &str, mode: Mode) -> bool {
    s.bytes().all(|c| {
        matches!(
            c,
            b'!' | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'@'
                | b'['
                | b']'
                | b'%'
        ) || !should_escape(c, mode)
    })
}

/// A URL's user information (Go's `Userinfo`), decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
struct UserInfo {
    username: Vec<u8>,
    password: Option<Vec<u8>>,
}

/// A parsed URL (Go's `url.URL`).  The decoded path and fragment are kept
/// with the forms they were written in, as Go keeps `RawPath` and
/// `RawFragment`, so that the URL prints as written when that is a valid
/// escaping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    scheme: String,
    opaque: String,
    user: Option<UserInfo>,
    host: Vec<u8>,
    path: Vec<u8>,
    raw_path: String,
    force_query: bool,
    raw_query: String,
    fragment: Vec<u8>,
    raw_fragment: String,
    omit_host: bool,
}

impl Url {
    /// Go's `url.Parse` of a URL whose scheme is `scheme` (as Go's storage
    /// calls it only for its known, lower-case schemes): `raw` is the
    /// whole URL, `scheme:` included.
    pub fn parse(raw: &str) -> Result<Url, String> {
        let (u, frag) = match raw.split_once('#') {
            Some((u, f)) => (u, Some(f)),
            None => (raw, None),
        };
        let mut url = parse(u).map_err(|e| format!("parse {}: {e}", go_quote(u.as_bytes())))?;
        if let Some(frag) = frag.filter(|f| !f.is_empty()) {
            url.set_fragment(frag)
                .map_err(|e| format!("parse {}: {e}", go_quote(raw.as_bytes())))?;
        }
        Ok(url)
    }

    /// The scheme, e.g., "s3".
    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    /// The host and port, decoded (Go's `Host`), e.g., an S3 bucket.
    pub fn host(&self) -> &[u8] {
        &self.host
    }

    /// The decoded path (Go's `Path`), e.g., `/key` of `s3://bucket/key`.
    pub fn path(&self) -> &[u8] {
        &self.path
    }

    /// The query as written, without its '?' (Go's `RawQuery`).
    pub fn raw_query(&self) -> &str {
        &self.raw_query
    }

    /// The decoded user name and password, if the URL has user
    /// information (Go's `User`).
    pub fn userinfo(&self) -> Option<(&[u8], Option<&[u8]>)> {
        self.user
            .as_ref()
            .map(|u| (u.username.as_slice(), u.password.as_deref()))
    }

    /// Go's `RequestURI`: the escaped path (or opaque part) and query an
    /// HTTP request line holds.
    pub fn request_uri(&self) -> String {
        let mut uri = self.opaque.clone();
        if uri.is_empty() {
            uri = self.escaped_path();
            if uri.is_empty() {
                uri = "/".into();
            }
        } else if uri.starts_with("//") {
            uri = format!("{}:{uri}", self.scheme);
        }
        if self.force_query || !self.raw_query.is_empty() {
            uri.push('?');
            uri.push_str(&self.raw_query);
        }
        uri
    }

    /// The URL as Go's HTTP client shows it in an error (its
    /// `stripPassword`): a password is "***".
    pub fn strip_password(&self) -> String {
        let s = self.to_string();
        match &self.user {
            Some(u) if u.password.is_some() => {
                let mut userinfo = escape(&u.username, Mode::UserPassword);
                userinfo.push(':');
                userinfo.push_str(&escape(
                    u.password.as_deref().unwrap_or(&[]),
                    Mode::UserPassword,
                ));
                let stripped = format!("{}:***@", escape(&u.username, Mode::UserPassword));
                s.replacen(&format!("{userinfo}@"), &stripped, 1)
            }
            _ => s,
        }
    }

    /// The URL without its user information or fragment, as an HTTP
    /// client sends it.
    pub fn without_user_and_fragment(&self) -> Url {
        let mut u = self.clone();
        u.user = None;
        u.fragment.clear();
        u.raw_fragment.clear();
        u
    }

    /// Whether the URL names a local file: a `file:` URL with a path and
    /// no host or opaque part (Go's `URI.isLocalFile`).
    pub fn is_local_file(&self) -> bool {
        self.scheme == "file"
            && self.host.is_empty()
            && self.opaque.is_empty()
            && !self.path.is_empty()
    }

    /// Go's `setPath`.
    fn set_path(&mut self, p: &str) -> Result<(), String> {
        self.path = unescape(p, Mode::Path)?;
        self.raw_path = if escape(&self.path, Mode::Path) == p {
            String::new()
        } else {
            p.to_string()
        };
        Ok(())
    }

    /// Go's `setFragment`.
    fn set_fragment(&mut self, f: &str) -> Result<(), String> {
        self.fragment = unescape(f, Mode::Fragment)?;
        self.raw_fragment = if escape(&self.fragment, Mode::Fragment) == f {
            String::new()
        } else {
            f.to_string()
        };
        Ok(())
    }

    /// Go's `EscapedPath`: the path as written when that is a valid
    /// escaping of it, else escaped.
    pub fn escaped_path(&self) -> String {
        if !self.raw_path.is_empty()
            && valid_encoded(&self.raw_path, Mode::Path)
            && unescape(&self.raw_path, Mode::Path).is_ok_and(|p| p == self.path)
        {
            return self.raw_path.clone();
        }
        if self.path == b"*" {
            return "*".into();
        }
        escape(&self.path, Mode::Path)
    }

    /// Go's `EscapedFragment`.
    fn escaped_fragment(&self) -> String {
        if !self.raw_fragment.is_empty()
            && valid_encoded(&self.raw_fragment, Mode::Fragment)
            && unescape(&self.raw_fragment, Mode::Fragment).is_ok_and(|f| f == self.fragment)
        {
            return self.raw_fragment.clone();
        }
        escape(&self.fragment, Mode::Fragment)
    }

    /// Go's `JoinPath` with one element.  A joined path that doesn't
    /// unescape leaves the path as it was, as Go's (which ignores the
    /// error) does.
    pub fn join(&self, name: &str) -> Url {
        let escaped = self.escaped_path();
        let mut p = if escaped.starts_with('/') {
            super::clean(&format!("{escaped}/{name}"))
        } else {
            super::clean(&format!("/{escaped}/{name}"))[1..].to_string()
        };
        if name.ends_with('/') && !p.ends_with('/') {
            p.push('/');
        }
        let mut url = self.clone();
        if url.set_path(&p).is_err() {
            return self.clone();
        }
        url
    }
}

/// Go's `parse` (with `viaRequest` false) of a URL without its fragment.
fn parse(raw: &str) -> Result<Url, String> {
    if raw.bytes().any(|b| b < b' ' || b == 0x7f) {
        return Err("net/url: invalid control character in URL".into());
    }
    let mut url = Url {
        scheme: String::new(),
        opaque: String::new(),
        user: None,
        host: Vec::new(),
        path: Vec::new(),
        raw_path: String::new(),
        force_query: false,
        raw_query: String::new(),
        fragment: Vec::new(),
        raw_fragment: String::new(),
        omit_host: false,
    };
    // Go's getScheme; storage parses only URLs with a known scheme.
    let (scheme, rest) = raw.split_once(':').ok_or("missing protocol scheme")?;
    url.scheme = scheme.to_ascii_lowercase();
    let mut rest = rest;
    if rest.ends_with('?') && rest.matches('?').count() == 1 {
        url.force_query = true;
        rest = &rest[..rest.len() - 1];
    } else if let Some((r, q)) = rest.split_once('?') {
        rest = r;
        url.raw_query = q.to_string();
    }
    if !rest.starts_with('/') {
        url.opaque = rest.to_string();
        return Ok(url);
    }
    let mut path = rest;
    if let Some(after) = rest.strip_prefix("//") {
        let i = after.find('/').unwrap_or(after.len());
        let (user, host) = parse_authority(&url.scheme, &after[..i])?;
        url.user = user;
        url.host = host;
        path = &after[i..];
    } else {
        url.omit_host = true;
    }
    url.set_path(path)?;
    Ok(url)
}

/// Go's `parseAuthority`: the user information and host of `user@host`.
fn parse_authority(scheme: &str, authority: &str) -> Result<(Option<UserInfo>, Vec<u8>), String> {
    let (userinfo, host) = match authority.rfind('@') {
        Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
        None => (None, authority),
    };
    let host = parse_host(scheme, host)?;
    let Some(userinfo) = userinfo else {
        return Ok((None, host));
    };
    if !valid_userinfo(userinfo) {
        return Err("net/url: invalid userinfo".into());
    }
    let user = match userinfo.split_once(':') {
        None => UserInfo {
            username: unescape(userinfo, Mode::UserPassword)?,
            password: None,
        },
        Some((name, password)) => UserInfo {
            username: unescape(name, Mode::UserPassword)?,
            password: Some(unescape(password, Mode::UserPassword)?),
        },
    };
    Ok((Some(user), host))
}

/// Go's `validUserinfo`.
fn valid_userinfo(s: &str) -> bool {
    s.chars().all(|r| {
        r.is_ascii_alphanumeric()
            || matches!(
                r,
                '-' | '.'
                    | '_'
                    | ':'
                    | '~'
                    | '!'
                    | '$'
                    | '&'
                    | '\''
                    | '('
                    | ')'
                    | '*'
                    | '+'
                    | ','
                    | ';'
                    | '='
                    | '%'
                    | '@'
            )
    })
}

/// Go's `validOptionalPort`: empty, or a colon and digits.
fn valid_optional_port(port: &str) -> bool {
    match port.strip_prefix(':') {
        Some(digits) => digits.bytes().all(|b| b.is_ascii_digit()),
        None => port.is_empty(),
    }
}

/// Go's `parseHost`: the decoded host (and port), checking an IP literal
/// in brackets and the port.  (Go 1.27 takes the port after the first
/// colon for http and https, unless `GODEBUG=urlstrictcolons=0`, and
/// after the last for other schemes.)
fn parse_host(scheme: &str, host: &str) -> Result<Vec<u8>, String> {
    match host.rfind('[') {
        Some(i) if i > 0 => return Err("invalid IP-literal".into()),
        Some(_) => {
            let close = host.rfind(']').ok_or("missing ']' in host")?;
            let colon_port = &host[close + 1..];
            if !valid_optional_port(colon_port) {
                return Err(format!(
                    "invalid port {} after host",
                    go_quote(colon_port.as_bytes())
                ));
            }
            let unescaped_port = unescape(colon_port, Mode::Host)?;
            let hostname = &host[1..close];
            let mut unescaped = match hostname.find("%25") {
                Some(z) => {
                    let mut h = unescape(&hostname[..z], Mode::Host)?;
                    h.extend(unescape(&hostname[z..], Mode::Zone)?);
                    h
                }
                None => unescape(hostname, Mode::Host)?,
            };
            match parse_addr(&unescaped) {
                Err(e) => return Err(format!("invalid host: {e}")),
                Ok(true) => return Err("invalid IP-literal".into()),
                Ok(false) => {}
            }
            unescaped.insert(0, b'[');
            unescaped.push(b']');
            unescaped.extend(unescaped_port);
            return Ok(unescaped);
        }
        None => {}
    }
    if let Some(first) = host.find(':') {
        let last = host.rfind(':').unwrap();
        let i = if scheme == "http" || scheme == "https" {
            first
        } else {
            last
        };
        let colon_port = &host[i..];
        if !valid_optional_port(colon_port) {
            return Err(format!(
                "invalid port {} after host",
                go_quote(colon_port.as_bytes())
            ));
        }
    }
    unescape(host, Mode::Host)
}

/// Go's `netip.ParseAddr`, reporting whether the address is IPv4, or
/// failing with Go's message.
fn parse_addr(s: &[u8]) -> Result<bool, String> {
    for &c in s {
        match c {
            b'.' => return parse_ipv4_fields(s, 0, s.len()).map(|_| true),
            b':' => return parse_ipv6(s).map(|_| false),
            b'%' => return Err(addr_error(s, "missing IPv6 address", None)),
            _ => {}
        }
    }
    Err(addr_error(s, "unable to parse IP", None))
}

/// Go's `parseAddrError` message.
fn addr_error(input: &[u8], msg: &str, at: Option<&[u8]>) -> String {
    match at {
        Some(at) if !at.is_empty() => {
            format!(
                "ParseAddr({}): {msg} (at {})",
                go_quote(input),
                go_quote(at)
            )
        }
        _ => format!("ParseAddr({}): {msg}", go_quote(input)),
    }
}

/// Go's `parseIPv4Fields` over `input[off..end]`.
fn parse_ipv4_fields(input: &[u8], off: usize, end: usize) -> Result<(), String> {
    let s = &input[off..end];
    let (mut val, mut pos, mut dig_len) = (0u32, 0, 0);
    for (i, &c) in s.iter().enumerate() {
        if c.is_ascii_digit() {
            if dig_len == 1 && val == 0 {
                return Err(addr_error(
                    input,
                    "IPv4 field has octet with leading zero",
                    None,
                ));
            }
            val = val * 10 + (c - b'0') as u32;
            dig_len += 1;
            if val > 255 {
                return Err(addr_error(input, "IPv4 field has value >255", None));
            }
        } else if c == b'.' {
            if i == 0 || i == s.len() - 1 || s[i - 1] == b'.' {
                return Err(addr_error(
                    input,
                    "IPv4 field must have at least one digit",
                    Some(&s[i..]),
                ));
            }
            if pos == 3 {
                return Err(addr_error(input, "IPv4 address too long", None));
            }
            pos += 1;
            val = 0;
            dig_len = 0;
        } else {
            return Err(addr_error(input, "unexpected character", Some(&s[i..])));
        }
    }
    if pos < 3 {
        return Err(addr_error(input, "IPv4 address too short", None));
    }
    Ok(())
}

/// Go's `parseIPv6`, checking only (the address itself isn't needed).
fn parse_ipv6(input: &[u8]) -> Result<(), String> {
    let mut s = input;
    let mut zone: &[u8] = b"";
    if let Some(i) = s.iter().position(|&c| c == b'%') {
        zone = &s[i + 1..];
        s = &s[..i];
        if zone.is_empty() {
            return Err(addr_error(input, "zone must be a non-empty string", None));
        }
    }
    let mut ellipsis: Option<usize> = None;
    if s.len() >= 2 && s[0] == b':' && s[1] == b':' {
        ellipsis = Some(0);
        s = &s[2..];
        if s.is_empty() {
            return Ok(());
        }
    }
    let mut i = 0;
    while i < 16 {
        let mut off = 0;
        let mut acc: u32 = 0;
        while off < s.len() {
            let Some(d) = hex_value(s[off]) else { break };
            acc = (acc << 4) + d as u32;
            if off > 3 {
                return Err(addr_error(
                    input,
                    "each group must have 4 or less digits",
                    Some(s),
                ));
            }
            if acc > 0xffff {
                return Err(addr_error(input, "IPv6 field has value >=2^16", Some(s)));
            }
            off += 1;
        }
        if off == 0 {
            return Err(addr_error(
                input,
                "each colon-separated field must have at least one digit",
                Some(s),
            ));
        }
        if off < s.len() && s[off] == b'.' {
            if ellipsis.is_none() && i != 12 {
                return Err(addr_error(
                    input,
                    "embedded IPv4 address must replace the final 2 fields of the address",
                    Some(s),
                ));
            }
            if i + 4 > 16 {
                return Err(addr_error(
                    input,
                    "too many hex fields to fit an embedded IPv4 at the end of the address",
                    Some(s),
                ));
            }
            let mut end = input.len();
            if !zone.is_empty() {
                end -= zone.len() + 1;
            }
            parse_ipv4_fields(input, end - s.len(), end)?;
            s = b"";
            i += 4;
            break;
        }
        i += 2;
        s = &s[off..];
        if s.is_empty() {
            break;
        }
        if s[0] != b':' {
            return Err(addr_error(
                input,
                "unexpected character, want colon",
                Some(s),
            ));
        } else if s.len() == 1 {
            return Err(addr_error(
                input,
                "colon must be followed by more characters",
                Some(s),
            ));
        }
        s = &s[1..];
        if s[0] == b':' {
            if ellipsis.is_some() {
                return Err(addr_error(input, "multiple :: in address", Some(s)));
            }
            ellipsis = Some(i);
            s = &s[1..];
            if s.is_empty() {
                break;
            }
        }
    }
    if !s.is_empty() {
        return Err(addr_error(input, "trailing garbage after address", Some(s)));
    }
    if i < 16 {
        if ellipsis.is_none() {
            return Err(addr_error(input, "address string too short", None));
        }
    } else if ellipsis.is_some() {
        return Err(addr_error(
            input,
            "the :: must expand to at least one field of zeros",
            None,
        ));
    }
    Ok(())
}

impl fmt::Display for Url {
    /// Go's `URL.String`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = String::new();
        if !self.scheme.is_empty() {
            buf.push_str(&self.scheme);
            buf.push(':');
        }
        if !self.opaque.is_empty() {
            buf.push_str(&self.opaque);
        } else {
            let no_host = self.host.is_empty() && self.user.is_none();
            if (!self.scheme.is_empty() || !no_host) && !(self.omit_host && no_host) {
                if !self.host.is_empty() || !self.path.is_empty() || self.user.is_some() {
                    buf.push_str("//");
                }
                if let Some(u) = &self.user {
                    buf.push_str(&escape(&u.username, Mode::UserPassword));
                    if let Some(p) = &u.password {
                        buf.push(':');
                        buf.push_str(&escape(p, Mode::UserPassword));
                    }
                    buf.push('@');
                }
                buf.push_str(&escape(&self.host, Mode::Host));
            }
            let mut path = self.escaped_path();
            if self.omit_host && no_host && path.starts_with("//") {
                // Keep the path from reading as an authority.
                buf.push_str("%2F");
                path.remove(0);
            }
            if !path.is_empty() && !path.starts_with('/') && !self.host.is_empty() {
                buf.push('/');
            }
            if buf.is_empty() && path.split('/').next().unwrap_or("").contains(':') {
                buf.push_str("./");
            }
            buf.push_str(&path);
        }
        if self.force_query || !self.raw_query.is_empty() {
            buf.push('?');
            buf.push_str(&self.raw_query);
        }
        if !self.fragment.is_empty() {
            buf.push('#');
            buf.push_str(&self.escaped_fragment());
        }
        f.write_str(&buf)
    }
}
