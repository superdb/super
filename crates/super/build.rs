//! Stamps `super -version` with the version of the source it's built
//! from, as Go's Makefile does (`git describe --tags --dirty --always`
//! passed with `-ldflags -X`), or with no tag to describe from, the
//! crate's version followed by `-g` and git's output (e.g.,
//! `v0.1.0-gd62ea0a-dirty`).  `SUPER_VERSION`, if set and not empty,
//! overrides it.  Without git (as in a source tarball), it's the crate's
//! version (`v0.1.0`), where Go's Makefile would give "unknown".

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=SUPER_VERSION");
    let crate_version = format!("v{}", env!("CARGO_PKG_VERSION"));
    let version = match std::env::var("SUPER_VERSION") {
        Ok(v) if !v.is_empty() => v,
        _ => match git(&["describe", "--tags", "--always"]) {
            Some(v) => {
                // git describe's "-dirty", computed without letting git
                // rewrite the index (as `describe --dirty` does), which
                // would make the next build see the index as changed.
                let dirty = git(&["status", "--porcelain", "-uno"]).map_or("", |_| "-dirty");
                if git(&["describe", "--tags", "--abbrev=0"]).is_none() {
                    // With no tag to describe from, git gives just the
                    // commit, so start from the crate's version instead,
                    // in describe's form.
                    format!("{crate_version}-g{v}{dirty}")
                } else {
                    format!("{v}{dirty}")
                }
            }
            None => crate_version,
        },
    };
    println!("cargo:rustc-env=SUPER_BUILD_VERSION={version}");
    // On macOS, link only the libraries the binary calls (it drops
    // libiconv), so dyld loads no more at each start than it needs
    // (P4-11; frameworks such as CoreFoundation it keeps, so they're kept
    // out of the build: see port/patches/iana-time-zone).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg-bins=-Wl,-dead_strip_dylibs");
    }
    // Rebuild when the commit or the index changes.  (An edit to a
    // tracked file that isn't staged doesn't trigger a rebuild, so
    // "-dirty" can lag until the next commit or `git add`.)  Cargo
    // reruns this script on every build for a path that doesn't exist,
    // so only paths that exist are named (packed-refs often doesn't).
    for (arg, files) in [
        ("--git-dir", &["HEAD", "index"][..]),
        ("--git-common-dir", &["refs/tags", "packed-refs"][..]),
    ] {
        if let Some(dir) = git(&["rev-parse", arg]) {
            for f in files {
                let path = format!("{dir}/{f}");
                if std::path::Path::new(&path).exists() {
                    println!("cargo:rerun-if-changed={path}");
                }
            }
        }
    }
}

/// The trimmed output of git with `args`, run in this crate's directory
/// without taking optional locks (so without refreshing the index), or
/// `None` if git fails or prints nothing.
fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("--no-optional-locks")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if s.is_empty() {
        return None;
    }
    // A relative git dir is relative to the directory git ran in.
    if (args.contains(&"--git-dir") || args.contains(&"--git-common-dir")) && !s.starts_with('/') {
        return Some(format!("{}/{s}", env!("CARGO_MANIFEST_DIR")));
    }
    Some(s)
}
