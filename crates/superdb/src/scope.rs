//! Scopes, which let two producers use one type name for different types.
//!
//! A type's scope is the empty string (the global scope), a path that starts
//! with a DNS name, or a UUID URN.  A scope is compared by its bytes, so one
//! that isn't in canonical form is rejected and never fixed.

use crate::error::{Error, Result};
use crate::types::Primitive;

/// The longest scope, in bytes.
const MAX_SCOPE: usize = 512;
/// The longest host of a scope, in bytes.
const MAX_HOST: usize = 253;

/// Fails if `scope` isn't a scope in canonical form or is empty.
pub fn check_scope(scope: &str) -> Result<()> {
    let Err(reason) = check(scope) else {
        return Ok(());
    };
    Err(Error::msg(match canonical(scope) {
        Some(s) => format!("scope {scope:?}: must be written {s:?}"),
        None => format!("scope {scope:?}: {reason}"),
    }))
}

fn check(scope: &str) -> std::result::Result<(), &'static str> {
    if scope.is_empty() {
        return Err("empty");
    }
    if scope.len() > MAX_SCOPE {
        return Err("longer than 512 bytes");
    }
    if let Some(uuid) = scope.strip_prefix("urn:uuid:") {
        return check_uuid(uuid);
    }
    if scope.starts_with("urn:") {
        return Err("the only URNs allowed are UUIDs");
    }
    let mut parts = scope.split('/');
    check_host(parts.next().unwrap_or(""))?;
    for segment in parts {
        check_segment(segment)?;
    }
    Ok(())
}

fn check_uuid(uuid: &str) -> std::result::Result<(), &'static str> {
    let ok = uuid.len() == 36
        && uuid.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => matches!(c, b'0'..=b'9' | b'a'..=b'f'),
        });
    if !ok {
        return Err("a UUID is 36 lowercase characters");
    }
    Ok(())
}

fn check_host(host: &str) -> std::result::Result<(), &'static str> {
    if host.len() > MAX_HOST {
        return Err("host longer than 253 bytes");
    }
    let labels: Vec<&str> = host.split('.').collect();
    for l in &labels {
        let ok = (1..=63).contains(&l.len())
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes()
                .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'-'));
        if !ok {
            return Err("must start with a DNS name in lowercase");
        }
    }
    if labels.len() < 2 {
        return Err("host must have a dot, as in \"example.com\"");
    }
    if labels[labels.len() - 1].bytes().all(|c| c.is_ascii_digit()) {
        return Err("host must not be an IP address");
    }
    Ok(())
}

fn check_segment(segment: &str) -> std::result::Result<(), &'static str> {
    if segment.is_empty() {
        return Err("has an empty path segment");
    }
    if segment == "." || segment == ".." {
        return Err("has a path segment \".\" or \"..\"");
    }
    let ok = segment.bytes().all(
        |c| matches!(c, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'+'),
    );
    if !ok {
        return Err("has a character not allowed in a path");
    }
    Ok(())
}

/// The scope `scope` was probably meant to be, for an error.
fn canonical(scope: &str) -> Option<String> {
    let mut s = scope.trim();
    if let Some(uuid) = s.get(..9).filter(|p| p.eq_ignore_ascii_case("urn:uuid:")) {
        s = &s[uuid.len()..];
        let s = format!("urn:uuid:{}", s.to_ascii_lowercase());
        return check(&s).is_ok().then_some(s);
    }
    for scheme in ["https://", "http://"] {
        if s.get(..scheme.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(scheme))
        {
            s = &s[scheme.len()..];
        }
    }
    let s = s.trim_end_matches('/');
    let (host, path) = s.split_at(s.find('/').unwrap_or(s.len()));
    let s = format!("{}{path}", host.to_ascii_lowercase());
    check(&s).is_ok().then_some(s)
}

/// Fails if a named type can't have the name `name` (Go's `CheckTypeName`).
/// A dot separates a scope from a name wherever both are written.
pub(crate) fn check_type_name(name: &str) -> Result<()> {
    if Primitive::from_name(name).is_some() {
        return Err(Error::msg(format!(
            "named type collides with primitive type: {name}"
        )));
    }
    if name.is_empty() {
        return Err(Error::msg("type name is empty"));
    }
    if name.contains('.') {
        return Err(Error::msg(format!(
            "type name {name:?} can't contain \".\"; declare a scope"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors() {
        for (scope, want) in [
            (
                "https://Acme.com/billing/",
                r#"scope "https://Acme.com/billing/": must be written "acme.com/billing""#,
            ),
            (
                "URN:UUID:6BA7B810-9DAD-11D1-80B4-00C04FD430C8",
                "scope \"URN:UUID:6BA7B810-9DAD-11D1-80B4-00C04FD430C8\": must be written \
                 \"urn:uuid:6ba7b810-9dad-11d1-80b4-00c04fd430c8\"",
            ),
            ("", r#"scope "": empty"#),
            (
                "localhost",
                r#"scope "localhost": host must have a dot, as in "example.com""#,
            ),
            (
                "10.0.0.1/a",
                r#"scope "10.0.0.1/a": host must not be an IP address"#,
            ),
            (
                "acme.com//a",
                r#"scope "acme.com//a": has an empty path segment"#,
            ),
            ("é", r#"scope "é": must start with a DNS name in lowercase"#),
        ] {
            assert_eq!(check_scope(scope).unwrap_err().to_string(), want);
        }
    }
}
