//! SuperSQL packages: their manifests, the package cache under
//! `$SUPER_HOME/packages`, and fetching packages from local directories,
//! GitHub repositories, and GitHub Gists.

mod fetch;
mod index;
mod install;
mod manifest;
mod path;
mod resolve;
mod semver;
mod source;
#[cfg(test)]
mod testutil;

pub use index::{Cache, Entry, Index};
pub use install::{Check, GetOptions, Installer};
pub use manifest::valid_name;
pub use resolve::{Resolver, link};
pub use semver::{Constraint, parse_spec};
pub use source::is_local_source;

pub type Result<T> = std::result::Result<T, String>;

/// Quotes `s` as Go's `%q` does.
fn quote(s: &str) -> String {
    superdb_sio::go_quote(s.as_bytes())
}
