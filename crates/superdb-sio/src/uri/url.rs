//! URLs and relative references, parsed by the fluent-uri crate (RFC 3986)
//! after percent-encoding the characters that people write in a path,
//! query or fragment but the RFC doesn't allow there (e.g., a space).
//!
//! A URL keeps its escapes and dot segments as written, since they matter
//! in an S3 key.  Decoded parts are bytes, since a percent escape can
//! decode to bytes that aren't UTF-8.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;

use fluent_uri::component::Authority;
use fluent_uri::{ParseError, ParseErrorKind, UriRef};
use percent_encoding::{AsciiSet, percent_decode_str, utf8_percent_encode};

use crate::util::go_quote;

/// The printable ASCII characters that RFC 3986 allows in no path, query or
/// fragment.  (Control characters aren't here, so they fail to parse.)
const DISALLOWED: &AsciiSet = &AsciiSet::EMPTY
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'<')
    .add(b'>')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

/// [`DISALLOWED`] and the '?' that would end a path.
const DISALLOWED_IN_PATH: &AsciiSet = &DISALLOWED.add(b'?');

/// Decoded bytes.
type Bytes<'a> = Cow<'a, [u8]>;

/// A parsed URL or relative reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url(UriRef<String>);

impl Url {
    /// Parses `raw`, an absolute URL or a relative reference.
    pub fn parse(raw: &str) -> Result<Url, String> {
        UriRef::parse(encode(raw)).map(Url).map_err(|(e, encoded)| {
            format!(
                "parse {}: {}",
                go_quote(raw.as_bytes()),
                describe(e, &encoded)
            )
        })
    }

    /// The scheme, e.g., "s3", in lower case, or empty if there's none.
    pub fn scheme(&self) -> &str {
        self.0.scheme().map_or("", |s| s.as_str())
    }

    /// The path of a URL with a scheme and a path that doesn't begin with a
    /// slash, e.g., `opaque` of `scheme:opaque`, escaped.  Such a URL's
    /// [`Url::path`] is empty.
    pub fn opaque(&self) -> &str {
        if self.is_opaque() {
            self.0.path().as_str()
        } else {
            ""
        }
    }

    fn is_opaque(&self) -> bool {
        self.0.has_scheme() && !self.0.has_authority() && self.0.path().is_rootless()
    }

    /// The decoded user name, empty if there's no user information.
    pub fn username(&self) -> Bytes<'_> {
        self.userinfo().map_or_else(Cow::default, |(u, _)| u)
    }

    /// The decoded password, empty if there's none.
    pub fn password(&self) -> Bytes<'_> {
        self.userinfo().and_then(|(_, p)| p).unwrap_or_default()
    }

    /// The decoded user name and password, if the URL has user information.
    pub fn userinfo(&self) -> Option<(Bytes<'_>, Option<Bytes<'_>>)> {
        let (user, password) = self.escaped_userinfo()?;
        Some((decode(user), password.map(decode)))
    }

    fn escaped_userinfo(&self) -> Option<(&str, Option<&str>)> {
        let userinfo = self.0.authority()?.userinfo()?.as_str();
        Some(match userinfo.split_once(':') {
            Some((user, password)) => (user, Some(password)),
            None => (userinfo, None),
        })
    }

    /// The decoded host without its port or the brackets of an IP literal.
    pub fn hostname(&self) -> Bytes<'_> {
        let host = self.0.authority().map_or("", |a| a.host());
        let literal = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
        decode(literal.unwrap_or(host))
    }

    /// The port's digits, without the colon, or empty.
    pub fn port(&self) -> &str {
        self.0
            .authority()
            .and_then(|a| a.port())
            .map_or("", |p| p.as_str())
    }

    /// The decoded host and port, e.g., an S3 bucket.
    pub fn host(&self) -> Bytes<'_> {
        decode(self.0.authority().map_or("", host_port))
    }

    /// The decoded path, e.g., `/key` of `s3://bucket/key`.
    pub fn path(&self) -> Bytes<'_> {
        decode(self.escaped_path())
    }

    /// The path, escaped.
    pub fn escaped_path(&self) -> &str {
        if self.is_opaque() {
            ""
        } else {
            self.0.path().as_str()
        }
    }

    /// The escaped query without its '?'.
    pub fn raw_query(&self) -> &str {
        self.0.query().map_or("", |q| q.as_str())
    }

    /// The decoded fragment.
    pub fn fragment(&self) -> Bytes<'_> {
        decode(self.0.fragment().map_or("", |f| f.as_str()))
    }

    /// The escaped path and query that an HTTP request line holds.
    pub fn request_uri(&self) -> String {
        let path = match self.0.path().as_str() {
            "" => "/",
            p => p,
        };
        match self.0.query() {
            Some(q) => format!("{path}?{q}"),
            None => path.to_string(),
        }
    }

    /// The URL with a password shown as "***", for an error.
    pub fn strip_password(&self) -> String {
        let s = self.to_string();
        match self.escaped_userinfo() {
            Some((user, Some(password))) => {
                s.replacen(&format!("{user}:{password}@"), &format!("{user}:***@"), 1)
            }
            _ => s,
        }
    }

    /// The URL without its user information or fragment, as an HTTP client
    /// sends it.
    pub fn without_user_and_fragment(&self) -> String {
        let s = self.0.strip_fragment().to_string();
        match self.0.authority().and_then(|a| a.userinfo()) {
            Some(userinfo) => s.replacen(&format!("{userinfo}@"), "", 1),
            None => s,
        }
    }

    /// Whether the URL names a local file: a `file:` URL with a path and
    /// no host or opaque part.
    pub fn is_local_file(&self) -> bool {
        self.scheme() == "file" && self.host().is_empty() && !self.escaped_path().is_empty()
    }

    /// The URL with `name`, whose percent escapes are kept, joined to its
    /// path and the result cleaned.  An opaque URL, or one whose joined path
    /// has a malformed escape, is returned as it is.
    pub fn join(&self, name: &str) -> Url {
        if self.is_opaque() {
            return self.clone();
        }
        let name = utf8_percent_encode(name, DISALLOWED_IN_PATH).to_string();
        let path = self.escaped_path();
        let mut joined = super::clean(&format!("/{path}/{name}"));
        if name.ends_with('/') && !joined.ends_with('/') {
            joined.push('/');
        }
        if !self.0.has_authority() && !path.starts_with('/') {
            joined.remove(0);
        }
        let s = self.0.as_str();
        let path_end = s.find(['?', '#']).unwrap_or(s.len());
        let (before, after) = (&s[..path_end - path.len()], &s[path_end..]);
        UriRef::parse(format!("{before}{joined}{after}")).map_or_else(|_| self.clone(), Url)
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Describes `e` by the text it's about, since its index is into `encoded`
/// rather than the URL as written.
fn describe(e: ParseError, encoded: &str) -> String {
    let quote = |n| {
        let text: String = encoded[e.index()..].chars().take(n).collect();
        go_quote(text.as_bytes())
    };
    match e.kind() {
        ParseErrorKind::InvalidPctEncodedOctet => format!("invalid URL escape {}", quote(3)),
        ParseErrorKind::UnexpectedChar => format!("unexpected character {}", quote(1)),
        ParseErrorKind::InvalidIpv6Addr => "invalid IPv6 address".into(),
    }
}

fn decode(s: &str) -> Bytes<'_> {
    percent_decode_str(s).into()
}

/// The host and port of `a`, escaped.
fn host_port(a: Authority<'_>) -> &str {
    let s = a.as_str();
    s.rsplit_once('@').map_or(s, |(_, host)| host)
}

/// `raw` with its scheme in lower case and the characters that RFC 3986
/// doesn't allow percent-encoded, except ASCII ones in the authority, where
/// they're more likely a mistake.  A '%' that doesn't begin an escape is
/// encoded only in the query.
fn encode(raw: &str) -> String {
    let (rest, fragment) = split(raw, '#');
    let (rest, query) = split(rest, '?');
    let (scheme, rest) = match rest.find([':', '/']) {
        Some(i) if rest[i..].starts_with(':') => rest.split_at(i + 1),
        _ => ("", rest),
    };
    let authority_len = match rest.strip_prefix("//") {
        Some(r) => 2 + r.find('/').unwrap_or(r.len()),
        None => 0,
    };
    let (authority, path) = rest.split_at(authority_len);
    let mut out = scheme.to_ascii_lowercase();
    out.extend(utf8_percent_encode(authority, &AsciiSet::EMPTY));
    out.extend(utf8_percent_encode(path, DISALLOWED));
    if let Some(query) = query {
        out.push('?');
        for (i, part) in query.split('%').enumerate() {
            if i > 0 {
                let is_escape =
                    part.len() >= 2 && part.as_bytes()[..2].iter().all(u8::is_ascii_hexdigit);
                out.push_str(if is_escape { "%" } else { "%25" });
            }
            out.extend(utf8_percent_encode(part, DISALLOWED));
        }
    }
    if let Some(fragment) = fragment {
        out.push('#');
        out.extend(utf8_percent_encode(fragment, DISALLOWED));
    }
    out
}

/// `s` before and after its first `delim`, if it has one.
fn split(s: &str, delim: char) -> (&str, Option<&str>) {
    match s.split_once(delim) {
        Some((before, after)) => (before, Some(after)),
        None => (s, None),
    }
}

/// Each key of the query's `key=value` settings (separated by `&`) with its
/// values in order, keys in order of first appearance.  Bytes that don't
/// decode to UTF-8 are replaced.
pub fn parse_query(query: &str) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (key, value) in form_urlencoded::parse(query.as_bytes()).into_owned() {
        match index.get(&key) {
            Some(&i) => out[i].1.push(value),
            None => {
                index.insert(key.clone(), out.len());
                out.push((key, vec![value]));
            }
        }
    }
    out
}
