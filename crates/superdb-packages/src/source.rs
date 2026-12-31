use std::fmt;
use std::path::Path;

use crate::path::{local_slash_path, to_string};
use crate::{Result, quote};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The absolute path of a local package directory.
    Local(String),
    GitHub {
        owner: String,
        repo: String,
        /// The slash-separated directory of the package or, if it's the root
        /// of the repository, empty.
        subdir: String,
        /// A branch, tag, or commit or, for the default branch, empty.
        git_ref: String,
    },
    Gist {
        id: String,
        /// A revision or, for the latest, empty.
        rev: String,
    },
}

/// Reports whether `s` is a local path rather than a remote source.  Local
/// paths must be absolute or begin with ".", "..", or "~" so that they aren't
/// confused with remote sources like github.com/owner/repo.
pub fn is_local_source(s: &str) -> bool {
    [".", "..", "~"].contains(&s)
        || ["./", "../", "~/"].iter().any(|p| s.starts_with(p))
        || Path::new(s).is_absolute()
        || (cfg!(windows) && (s.starts_with(r".\") || s.starts_with(r"..\")))
}

fn is_github_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

pub(crate) fn is_hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Source {
    /// Parses a package source, where a remote source may begin with
    /// `https://`:
    ///
    /// ```text
    /// /abs/path, ./rel/path, ../rel/path, ~/path   local directory
    /// github.com/owner/repo[/subdir][@ref]         GitHub repository
    /// github.com/owner/repo/tree/ref[/subdir]      GitHub URL from a browser
    /// gist.github.com/[user/]id[@rev]              GitHub Gist
    /// ```
    pub fn parse(s: &str) -> Result<Source> {
        if is_local_source(s) {
            let path = match s.strip_prefix('~') {
                Some(rest) => {
                    let home = superdb_sio::home_dir().ok_or("cannot locate home directory")?;
                    to_string(&home) + rest
                }
                None => s.to_string(),
            };
            return Ok(Source::Local(superdb_sio::uri::go_abs(&path)));
        }
        let rest = s.strip_prefix("https://").unwrap_or(s);
        let rest = rest.strip_prefix("http://").unwrap_or(rest);
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (host, rest) = rest.split_once('/').unwrap_or((rest, ""));
        match host.to_lowercase().as_str() {
            "github.com" | "www.github.com" => parse_github(s, rest),
            "gist.github.com" => parse_gist(s, rest),
            _ => Err(format!(
                "unrecognized package source {} (a local path must begin with /, ./, ../, or ~)",
                quote(s)
            )),
        }
    }
}

/// Splits `rest` of the source `orig` at an @, after which is a `what`, empty if
/// there's no @.
fn split_at<'a>(orig: &str, rest: &'a str, what: &str) -> Result<(&'a str, &'a str)> {
    match rest.split_once('@') {
        Some((_, "")) => Err(format!("package source {orig} is missing a {what} after @")),
        Some(parts) => Ok(parts),
        None => Ok((rest, "")),
    }
}

fn parse_github(orig: &str, rest: &str) -> Result<Source> {
    let orig = quote(orig);
    let (rest, mut git_ref) = split_at(&orig, rest, "ref")?;
    let parts: Vec<&str> = rest.split('/').collect();
    let (owner, repo, mut sub) = match parts.as_slice() {
        [owner, repo, sub @ ..] if is_github_name(owner) && is_github_name(repo) => {
            (owner, repo, sub)
        }
        _ => {
            return Err(format!(
                "package source {orig} must name a GitHub repository as github.com/owner/repo"
            ));
        }
    };
    if git_ref.is_empty()
        && let ["tree", r, rest @ ..] = sub
    {
        // The tree URLs of GitHub's web pages put the ref (assumed here to
        // contain no slash) before the subdirectory.
        git_ref = r;
        sub = rest;
    }
    let subdir = sub.join("/");
    if !sub.is_empty() && !local_slash_path(&subdir) {
        return Err(format!("package source {orig} has an invalid subdirectory"));
    }
    Ok(Source::GitHub {
        owner: owner.to_string(),
        repo: repo.strip_suffix(".git").unwrap_or(repo).to_string(),
        subdir,
        git_ref: git_ref.to_string(),
    })
}

fn parse_gist(orig: &str, rest: &str) -> Result<Source> {
    let orig = quote(orig);
    let (rest, rev) = split_at(&orig, rest, "revision")?;
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        [id] | [_, id] if is_hex(id) && (rev.is_empty() || is_hex(rev)) => Ok(Source::Gist {
            id: id.to_string(),
            rev: rev.to_string(),
        }),
        _ => Err(format!(
            "package source {orig} must name a Gist as gist.github.com/[user/]id"
        )),
    }
}

/// The canonical form of a source, which [`Source::parse`] parses into it.
impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let at = match self {
            Source::Local(path) => return f.write_str(path),
            Source::GitHub {
                owner,
                repo,
                subdir,
                git_ref,
            } => {
                write!(f, "github.com/{owner}/{repo}")?;
                if !subdir.is_empty() {
                    write!(f, "/{subdir}")?;
                }
                git_ref
            }
            Source::Gist { id, rev } => {
                write!(f, "gist.github.com/{id}")?;
                rev
            }
        };
        if !at.is_empty() {
            write!(f, "@{at}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        let github = |subdir: &str, git_ref: &str| Source::GitHub {
            owner: "o".into(),
            repo: "r".into(),
            subdir: subdir.into(),
            git_ref: git_ref.into(),
        };
        let gist = |rev: &str| Source::Gist {
            id: "abc123".into(),
            rev: rev.into(),
        };
        for (s, expected) in [
            ("github.com/o/r", github("", "")),
            ("https://github.com/o/r.git", github("", "")),
            ("github.com/o/r/pkgs/geo@v1.0", github("pkgs/geo", "v1.0")),
            (
                "https://github.com/o/r/tree/main/a/b",
                github("a/b", "main"),
            ),
            ("gist.github.com/abc123", gist("")),
            ("https://gist.github.com/user/abc123@ff", gist("ff")),
        ] {
            let src = Source::parse(s).unwrap();
            assert_eq!(src, expected, "{s}");
            assert_eq!(Source::parse(&src.to_string()), Ok(src));
        }
        assert_eq!(
            Source::parse("./geo"),
            Ok(Source::Local(superdb_sio::uri::go_abs("geo")))
        );
        for bad in [
            "geo",
            "example.com/x",
            "github.com/o",
            "github.com/o/r@",
            "github.com/o/r/../x",
            "gist.github.com/a/b/c",
            "gist.github.com/xyz",
        ] {
            assert!(Source::parse(bad).is_err(), "{bad}");
        }
    }
}
