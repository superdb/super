use std::cmp::Ordering;

use crate::manifest::{invalid_name_error, valid_name};
use crate::{Result, quote};

/// Reports whether `v` is a version of the form MAJOR.MINOR.PATCH, where
/// each part is a decimal number without leading zeros.
pub fn valid_version(v: &str) -> bool {
    parse_parts(v).is_some_and(|p| p.len() == 3)
}

pub fn compare_versions(a: &str, b: &str) -> Ordering {
    parse_parts(a).cmp(&parse_parts(b))
}

fn parse_parts(v: &str) -> Option<Vec<i64>> {
    let parts = v
        .split('.')
        .map(|s| {
            let valid = !s.is_empty()
                && s.bytes().all(|b| b.is_ascii_digit())
                && (s.len() == 1 || !s.starts_with('0'));
            valid.then(|| s.parse().ok()).flatten()
        })
        .collect::<Option<Vec<i64>>>()?;
    (parts.len() <= 3).then_some(parts)
}

/// Selects versions by a prefix of MAJOR.MINOR.PATCH, e.g., "1" selects
/// 1.x.x, "1.2" selects 1.2.x, "1.2.3" selects only 1.2.3, and the empty
/// constraint selects any version.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Constraint {
    parts: Vec<i64>,
}

impl Constraint {
    pub fn parse(s: &str) -> Result<Constraint> {
        if s.is_empty() {
            return Ok(Constraint::default());
        }
        match parse_parts(s) {
            Some(parts) => Ok(Constraint { parts }),
            None => Err(format!(
                "version {} must be of the form MAJOR, MAJOR.MINOR, or MAJOR.MINOR.PATCH",
                quote(s)
            )),
        }
    }

    pub fn matches(&self, version: &str) -> bool {
        parse_parts(version).is_some_and(|p| p.starts_with(&self.parts))
    }
}

impl std::fmt::Display for Constraint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let parts: Vec<String> = self.parts.iter().map(i64::to_string).collect();
        f.write_str(&parts.join("."))
    }
}

/// Parses a package reference of the form name or name@version, where
/// version is a [`Constraint`].
pub fn parse_spec(spec: &str) -> Result<(String, Constraint)> {
    let (name, version) = spec.split_once('@').unwrap_or((spec, ""));
    if !valid_name(name) {
        return Err(invalid_name_error(name));
    }
    if spec.ends_with('@') {
        return Err(format!(
            "package reference {} is missing a version after @",
            quote(spec)
        ));
    }
    Ok((name.to_string(), Constraint::parse(version)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        for v in ["0.0.0", "1.2.3", "10.20.30"] {
            assert!(valid_version(v), "{v}");
        }
        for v in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.2.-3",
            "1.2.+3",
            "1.2.3-rc1",
            "v1.2.3",
            "1..3",
            "1.2.99999999999999999999",
        ] {
            assert!(!valid_version(v), "{v}");
        }
        assert_eq!(compare_versions("1.2.3", "1.10.0"), Ordering::Less);
        assert_eq!(compare_versions("1.2.3", "1.2.3"), Ordering::Equal);
        assert_eq!(compare_versions("2.0.0", "1.99.99"), Ordering::Greater);
    }

    #[test]
    fn constraints() {
        for (constraint, version, matches) in [
            ("", "1.2.3", true),
            ("1", "1.2.3", true),
            ("1", "2.0.0", false),
            ("1.2", "1.2.9", true),
            ("1.2", "1.3.0", false),
            ("1.2.3", "1.2.3", true),
            ("1.2.3", "1.2.4", false),
        ] {
            let c = Constraint::parse(constraint).unwrap();
            assert_eq!(c.matches(version), matches, "{constraint} {version}");
        }
        assert!(Constraint::parse("1.x").is_err());
        let (name, c) = parse_spec("geo@1.2").unwrap();
        assert_eq!((name.as_str(), c.to_string().as_str()), ("geo", "1.2"));
        for bad in ["geo@", "1geo", "geo-x@1", "geo@1.2.3.4"] {
            assert!(parse_spec(bad).is_err(), "{bad}");
        }
    }
}
