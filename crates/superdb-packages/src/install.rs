use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use superdb::Timestamp;
use superdb_compiler::parser::Package;
use superdb_runtime::context::Context;
use superdb_sio::goerr;

use crate::Result;
use crate::fetch::Fetcher;
use crate::index::{Cache, Entry, Index};
use crate::manifest::{MANIFEST_FILE, Manifest, invalid_name_error, valid_name};
use crate::path::{mkdir_all, remove_all, rename, to_string, write_file};
use crate::resolve::load_package;
use crate::semver::parse_spec;
use crate::source::Source;

pub type Check<'a> = Box<dyn Fn(&Package) -> Result<()> + 'a>;

pub struct Installer<'a> {
    pub cache: Cache,
    pub(crate) fetcher: Fetcher,
    pub check: Option<Check<'a>>,
}

#[derive(Clone, Debug, Default)]
pub struct GetOptions {
    pub update: bool,
    /// Installs a local package in place, without copying it.
    pub link: bool,
    /// If not empty, overrides the package name in its manifest.
    pub install_as: String,
}

/// A directory that's removed when it's dropped.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl<'a> Installer<'a> {
    /// Returns an installer of packages in `cache` that checks nothing and
    /// fetches packages with [`Fetcher::from_env`].
    pub fn new(cache: Cache) -> Installer<'a> {
        Installer {
            cache,
            fetcher: Fetcher::from_env(),
            check: None,
        }
    }

    pub fn get(&self, ctx: &Arc<Context>, source: &str, opts: &GetOptions) -> Result<Entry> {
        let src = Source::parse(source)?;
        if !opts.install_as.is_empty() && !valid_name(&opts.install_as) {
            return Err(invalid_name_error(&opts.install_as));
        }
        let link = match &src {
            Source::Local(dir) if opts.link => Some(dir),
            _ if opts.link => {
                return Err(format!("only a local package can be linked, not {src}"));
            }
            _ => None,
        };
        let _lock = self.cache.lock(ctx)?;
        let ix = self.cache.load_index()?;
        match link {
            Some(dir) => self.link(ix, dir, opts),
            None => self.install(ctx, ix, &src, opts),
        }
    }

    /// Reinstalls the highest installed version of the package referenced by
    /// `spec` (e.g., geo or geo@1) from the source it was installed from.
    /// Since the source may now provide a different version, this may install
    /// a version alongside the one it updates.
    pub fn update(&self, ctx: &Arc<Context>, spec: &str) -> Result<Entry> {
        let (name, c) = parse_spec(spec)?;
        let ix = self.cache.load_index()?;
        let e = ix
            .lookup(&name, &[c])
            .ok_or_else(|| format!("no installed package matches {spec}"))?;
        let opts = GetOptions {
            update: true,
            link: e.linked,
            install_as: e.name.clone(),
        };
        self.get(ctx, &e.source, &opts)
    }

    fn link(&self, mut ix: Index, dir: &str, opts: &GetOptions) -> Result<Entry> {
        let pkg = self.load(Path::new(dir), opts)?;
        let e = Entry {
            name: pkg.name,
            version: pkg.version,
            source: dir.to_string(),
            path: dir.to_string(),
            sha: String::new(),
            fetched: now(),
            linked: true,
        };
        check_replace(&ix, &e, &pkg.scope, opts.update)?;
        // Entries linking this name to the same directory for other versions
        // are stale since the directory now holds this version.
        ix.entries
            .retain(|old| !(old.linked && old.name == e.name && old.path == e.path));
        self.replace(ix, &e, None)?;
        Ok(e)
    }

    fn install(
        &self,
        ctx: &Arc<Context>,
        ix: Index,
        src: &Source,
        opts: &GetOptions,
    ) -> Result<Entry> {
        let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH);
        let stage = self.cache.dir().join(format!(
            ".stage-{}-{}",
            std::process::id(),
            since_epoch.unwrap_or_default().as_nanos()
        ));
        mkdir_all(&stage)?;
        let staging = Staging(stage);
        let stage = &staging.0.join("package");
        let label = src.to_string();
        let (dir, sha) = match src {
            Source::Local(dir) => (PathBuf::from(dir), String::new()),
            _ => {
                let dir = staging.0.join("download");
                let sha = self.fetcher.fetch(ctx, src, &dir)?;
                (dir, sha)
            }
        };
        copy_package(&dir, stage).map_err(|e| relabel(&e, &dir, &label))?;
        let pkg = self
            .load(stage, opts)
            .map_err(|e| relabel(&e, stage, &label))?;
        let e = Entry {
            path: to_string(&self.cache.package_dir(&pkg.name, &pkg.version)),
            name: pkg.name,
            version: pkg.version,
            source: label,
            sha,
            fetched: now(),
            linked: false,
        };
        check_replace(&ix, &e, &pkg.scope, opts.update)?;
        ctx.err().map_err(|e| e.to_string())?;
        self.replace(ix, &e, Some(stage))?;
        Ok(e)
    }

    /// Reads and checks the package in `dir`, naming it as it's to be installed.
    fn load(&self, dir: &Path, opts: &GetOptions) -> Result<Package> {
        let mut pkg = load_package(dir, !opts.link)?;
        if !opts.install_as.is_empty() {
            pkg.name = opts.install_as.clone();
        }
        if let Some(check) = &self.check {
            check(&pkg)?;
        }
        Ok(pkg)
    }

    /// Installs `e` in `ix`, moving the package from `stage`, if any, to
    /// `e.path`, and removes the cached copy of any entry `e` replaces.
    fn replace(&self, mut ix: Index, e: &Entry, stage: Option<&Path>) -> Result<()> {
        // A copy elsewhere is removed once the index no longer refers to it.
        let old_path = ix
            .find(&e.name, &e.version)
            .filter(|old| !old.linked && old.path != e.path)
            .map(|old| old.path.clone());
        let _trash = match stage {
            Some(stage) => move_dir(stage, Path::new(&e.path))?,
            None => None,
        };
        ix.put(e.clone());
        self.cache.save_index(&ix)?;
        match old_path {
            Some(p) => self.remove_copy(Path::new(&p)),
            None => Ok(()),
        }
    }

    /// Uninstalls the versions of a package referenced by `spec` (e.g., geo
    /// for all versions or geo@1.2.3 for one) and returns their entries.  The
    /// directory of a linked package isn't removed.
    pub fn remove(&self, ctx: &Context, spec: &str) -> Result<Vec<Entry>> {
        let (name, c) = parse_spec(spec)?;
        let _lock = self.cache.lock(ctx)?;
        let mut ix = self.cache.load_index()?;
        let removed = ix.select(&name, &c);
        if removed.is_empty() {
            return Err(format!("no installed package matches {spec}"));
        }
        ix.entries.retain(|e| !removed.contains(e));
        self.cache.save_index(&ix)?;
        for e in removed.iter().filter(|e| !e.linked) {
            self.remove_copy(Path::new(&e.path))?;
        }
        let _ = std::fs::remove_dir(self.cache.dir().join(name));
        Ok(removed)
    }

    /// Removes `dir`, which must be in the cache.
    fn remove_copy(&self, dir: &Path) -> Result<()> {
        match dir.strip_prefix(self.cache.dir()) {
            Ok(rel)
                if rel != Path::new("")
                    && rel
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_))) =>
            {
                remove_all(dir)
            }
            _ => Err(format!(
                "refusing to remove {}, which is outside the package cache {}",
                dir.display(),
                self.cache.dir().display()
            )),
        }
    }
}

/// The current time, truncated to the second.
fn now() -> Timestamp {
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH);
    Timestamp(since_epoch.unwrap_or_default().as_secs() as i64 * 1_000_000_000)
}

fn relabel(msg: &str, dir: &Path, label: &str) -> String {
    msg.replace(&to_string(dir), label)
}

/// Fails if `e`, an entry for the package whose manifest names it
/// `manifest_name`, can't be installed because of an entry in `ix`.
fn check_replace(ix: &Index, e: &Entry, manifest_name: &str, update: bool) -> Result<()> {
    // Names that differ only in case share a directory on a case-insensitive
    // file system.
    if let Some(old) = ix
        .entries
        .iter()
        .find(|old| old.name != e.name && old.name.eq_ignore_ascii_case(&e.name))
    {
        return Err(format!(
            "package name {} differs only in case from installed package {old} (use -as to install under another name)",
            e.name
        ));
    }
    // The versions installed under a name must be of one package, since a query
    // may use any of them.
    for old in ix.entries.iter().filter(|old| old.name == e.name) {
        if update && old.version == e.version {
            continue;
        }
        // A package that can't be read can't be used either.
        if let Ok(m) = Manifest::read(Path::new(&old.path))
            && m.name != manifest_name
        {
            return Err(format!(
                "{old} is already installed from another package, {}, not {manifest_name} (use -as to install under another name)",
                m.name
            ));
        }
    }
    match ix.find(&e.name, &e.version) {
        Some(old) if !update => Err(format!(
            "{old} is already installed from {} (use -u to replace it)",
            old.source
        )),
        _ => Ok(()),
    }
}

/// Moves the directory `src` to `dst`, where any directory already there is
/// moved aside, to be removed when the returned value is dropped, or put back
/// if the move fails.
fn move_dir(src: &Path, dst: &Path) -> Result<Option<Staging>> {
    if let Some(parent) = dst.parent() {
        mkdir_all(parent)?;
    }
    // A directory may be there without an index entry if an earlier install
    // failed, so check the file system.
    if !dst.exists() {
        rename(src, dst)?;
        return Ok(None);
    }
    let mut trash = src.as_os_str().to_owned();
    trash.push(".old");
    let trash = PathBuf::from(trash);
    rename(dst, &trash)?;
    if let Err(e) = rename(src, dst) {
        let _ = std::fs::rename(&trash, dst);
        return Err(e);
    }
    Ok(Some(Staging(trash)))
}

fn copy_package(src: &Path, dst: &Path) -> Result<()> {
    let m = Manifest::read(src)?;
    let scripts = m.script_paths(src)?;
    for from in scripts.iter().chain([&src.join(MANIFEST_FILE)]) {
        let to = dst.join(from.strip_prefix(src).expect("file is in the package"));
        let mut f = std::fs::File::open(from).map_err(|e| goerr::path_error("open", from, &e))?;
        write_file(&to, &mut f)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::semver::Constraint;
    use crate::testutil::*;
    use tempfile::TempDir;

    fn opts(update: bool, link: bool, install_as: &str) -> GetOptions {
        GetOptions {
            update,
            link,
            install_as: install_as.into(),
        }
    }

    fn installed(ix: &Index) -> Vec<String> {
        ix.entries().iter().map(Entry::to_string).collect()
    }

    fn constraint(s: &str) -> Constraint {
        Constraint::parse(s).unwrap()
    }

    #[test]
    fn install_local() {
        let src = temp_geo("1.0.0", "const A = 1");
        write_files(src.path(), &[("README.md", ""), ("src/other.spq", "")]);
        let source = str(src.path());
        let (_dir, inst) = installer();
        let e = inst.get(&ctx(), source, &GetOptions::default()).unwrap();
        let path = inst.cache.package_dir("geo", "1.0.0");
        assert_eq!(e.path, str(&path));
        assert_eq!(read(path.join("src/geo.spq")), "const A = 1");
        // Only the manifest and the scripts it lists are copied.
        assert!(path.join("package.sup").exists());
        assert!(!path.join("README.md").exists());
        assert!(!path.join("src/other.spq").exists());

        let err = inst
            .get(&ctx(), source, &GetOptions::default())
            .unwrap_err();
        assert!(err.starts_with("geo@1.0.0 is already installed"), "{err}");

        write_files(src.path(), &[("src/geo.spq", "const A = 2")]);
        inst.get(&ctx(), source, &opts(true, false, "")).unwrap();
        assert_eq!(read(path.join("src/geo.spq")), "const A = 2");

        write_files(src.path(), &[("package.sup", &manifest("geo", "1.1.0"))]);
        inst.get(&ctx(), source, &GetOptions::default()).unwrap();
        inst.get(&ctx(), source, &opts(false, false, "g2")).unwrap();
        let ix = inst.cache.load_index().unwrap();
        assert_eq!(installed(&ix), ["g2@1.1.0", "geo@1.0.0", "geo@1.1.0"]);
        let lookup = |c: &str| ix.lookup("geo", &[constraint(c)]).map(|e| &*e.version);
        assert_eq!(lookup("1.0"), Some("1.0.0"));
        assert_eq!(lookup(""), Some("1.1.0"));
        assert_eq!(lookup("2"), None);

        assert_eq!(inst.remove(&ctx(), "geo@1.0.0").unwrap().len(), 1);
        assert!(!path.exists());
        assert!(inst.cache.package_dir("geo", "1.1.0").exists());
        assert_eq!(inst.remove(&ctx(), "geo").unwrap().len(), 1);
        assert!(!inst.cache.dir().join("geo").exists());
        assert_eq!(
            inst.remove(&ctx(), "geo"),
            Err("no installed package matches geo".into())
        );
    }

    #[test]
    fn install_another_package() {
        let geo = |host: &str, version: &str| {
            let m = manifest("geo", version).replace("acme.com", host);
            temp_package(&[("package.sup", &m), ("src/geo.spq", "")])
        };
        let (_dir, inst) = installer();
        let get = |src: &TempDir, update, link, install_as| {
            inst.get(&ctx(), str(src.path()), &opts(update, link, install_as))
        };
        get(&geo("acme.com", "1.0.0"), false, false, "").unwrap();
        get(&geo("acme.com", "1.1.0"), false, false, "").unwrap();
        let other = geo("other.com", "2.0.0");
        for (update, link) in [(false, false), (true, false), (false, true)] {
            assert_eq!(
                get(&other, update, link, ""),
                Err("geo@1.0.0 is already installed from another package, acme.com/geo, not other.com/geo (use -as to install under another name)".into())
            );
        }
        assert_eq!(get(&other, false, false, "geo2").unwrap().name, "geo2");
        // The only version of a package may be replaced.
        inst.remove(&ctx(), "geo@1.0").unwrap();
        let other = geo("other.com", "1.1.0");
        assert!(get(&other, false, false, "").is_err());
        get(&other, true, false, "").unwrap();
    }

    #[test]
    fn install_name_differing_in_case() {
        let (_dir, inst) = installer();
        let geo = temp_geo("1.0.0", "const A = 1");
        let get = |src: &TempDir, update, link, install_as| {
            inst.get(&ctx(), str(src.path()), &opts(update, link, install_as))
        };
        let e = get(&geo, false, false, "").unwrap();
        let other = temp_package(&[
            ("package.sup", &manifest("Geo", "1.0.0")),
            ("src/Geo.spq", "const A = 2"),
        ]);
        for (update, link) in [(false, false), (true, false), (false, true)] {
            assert_eq!(
                get(&other, update, link, ""),
                Err("package name Geo differs only in case from installed package geo@1.0.0 (use -as to install under another name)".into())
            );
        }
        assert_eq!(read(Path::new(&e.path).join("src/geo.spq")), "const A = 1");
        get(&other, false, false, "geo2").unwrap();
    }

    #[test]
    fn cancel_while_locked() {
        let (_dir, inst) = installer();
        let geo = temp_geo("1.0.0", "");
        let held = inst.cache.lock(&ctx()).unwrap();
        let waiting = ctx();
        std::thread::scope(|s| {
            let cache = inst.cache.clone();
            let get = s.spawn(|| {
                Installer::new(cache).get(&waiting, str(geo.path()), &GetOptions::default())
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(!get.is_finished());
            waiting.cancel();
            assert_eq!(get.join().unwrap(), Err("context canceled".into()));
        });
        drop(held);
        assert!(inst.cache.load_index().unwrap().entries.is_empty());
    }

    #[test]
    fn install_link() {
        let src = temp_geo("1.0.0", "const A = 1");
        let source = str(src.path());
        let (_dir, inst) = installer();
        inst.get(&ctx(), source, &GetOptions::default()).unwrap();
        // Linking replaces the copy of the same version.
        let e = inst.get(&ctx(), source, &opts(true, true, "")).unwrap();
        assert!(e.linked);
        assert_eq!(e.path, source);
        assert!(!inst.cache.package_dir("geo", "1.0.0").exists());
        // Relinking after a version change replaces the stale entry.
        write_files(src.path(), &[("package.sup", &manifest("geo", "1.1.0"))]);
        inst.get(&ctx(), source, &opts(false, true, "")).unwrap();
        // Linking under another name doesn't.
        inst.get(&ctx(), source, &opts(false, true, "g2")).unwrap();
        let ix = inst.cache.load_index().unwrap();
        assert_eq!(installed(&ix), ["g2@1.1.0", "geo@1.1.0"]);
        // Removing a linked package leaves its directory.
        inst.remove(&ctx(), "geo").unwrap();
        assert!(src.path().join("src/geo.spq").exists());
        assert_eq!(
            inst.get(&ctx(), "github.com/o/r", &opts(false, true, "")),
            Err("only a local package can be linked, not github.com/o/r".into())
        );
    }

    #[test]
    fn failed_check() {
        let src = temp_package(&[
            (
                "package.sup",
                r#"{name:"acme.com/geo",version:"1.0.0",scripts:["src/a.spq","src/b.spq"]}"#,
            ),
            ("src/a.spq", ""),
            ("src/b.spq", ""),
        ]);
        let names = RefCell::new(Vec::new());
        let (_dir, inst) = installer();
        let inst = Installer {
            check: Some(Box::new(|pkg| {
                names
                    .borrow_mut()
                    .extend(pkg.files.iter().map(|f| f.name.clone()));
                Err(format!("error in {}", pkg.files[0].name))
            })),
            ..inst
        };
        let err = inst.get(&ctx(), str(src.path()), &GetOptions::default());
        // The error names the source rather than the staging directory.
        let a = src.path().join("src").join("a.spq");
        assert_eq!(err, Err(format!("error in {}", a.display())));
        let names = names.borrow();
        assert_eq!(names.len(), 2);
        assert!(names[0].ends_with("a.spq") && names[1].ends_with("b.spq"));
        assert!(inst.cache.load_index().unwrap().entries.is_empty());
        let left: Vec<_> = std::fs::read_dir(inst.cache.dir())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["index.lock"], "staging directory not removed");
    }

    #[test]
    fn move_dir_rolls_back() {
        let tmp = temp_package(&[("stage/a", "new"), ("dst/a", "old")]);
        let (stage, dst) = (tmp.path().join("stage"), tmp.path().join("dst"));
        assert!(move_dir(&tmp.path().join("missing"), &dst).is_err());
        assert_eq!(read(dst.join("a")), "old");
        assert!(move_dir(&stage, &dst).unwrap().is_some());
        assert_eq!(read(dst.join("a")), "new");
        assert!(!tmp.path().join("stage.old").exists());
    }

    #[test]
    fn replace_missing_copy() {
        let src = temp_geo("1.0.0", "const A = 1");
        let (_dir, inst) = installer();
        let source = str(src.path());
        let e = inst.get(&ctx(), source, &GetOptions::default()).unwrap();
        std::fs::remove_dir_all(&e.path).unwrap();
        inst.get(&ctx(), source, &opts(true, false, "")).unwrap();
        assert_eq!(read(Path::new(&e.path).join("src/geo.spq")), "const A = 1");
    }

    #[test]
    fn concurrent_installs() {
        const N: usize = 10;
        let (_dir, inst) = installer();
        std::thread::scope(|s| {
            for i in 0..N {
                let cache = inst.cache.clone();
                s.spawn(move || {
                    let src = temp_package(&[
                        ("package.sup", &manifest(&format!("p{i}"), "1.0.0")),
                        (&format!("src/p{i}.spq"), ""),
                    ]);
                    Installer::new(cache)
                        .get(&ctx(), str(src.path()), &GetOptions::default())
                        .unwrap();
                });
            }
        });
        assert_eq!(inst.cache.load_index().unwrap().entries.len(), N);
    }

    #[test]
    fn relocatable_cache() {
        let src = temp_geo("1.0.0", "const A = 1");
        let source = str(src.path());
        let home = tempfile::tempdir().unwrap();
        let inst = Installer::new(Cache::new(home.path().join("old").join("packages")));
        inst.get(&ctx(), source, &GetOptions::default()).unwrap();
        inst.get(&ctx(), source, &opts(false, true, "linked"))
            .unwrap();
        std::fs::rename(home.path().join("old"), home.path().join("new")).unwrap();
        let inst = Installer::new(Cache::new(home.path().join("new").join("packages")));
        let ix = inst.cache.load_index().unwrap();
        let geo = inst.cache.package_dir("geo", "1.0.0");
        assert_eq!(ix.lookup("geo", &[]).unwrap().path, str(&geo));
        assert_eq!(ix.lookup("linked", &[]).unwrap().path, source);
        inst.remove(&ctx(), "geo").unwrap();
        assert!(!geo.exists());
    }

    #[test]
    fn remove_copy_outside_cache() {
        let (dir, inst) = installer();
        let cache = inst.cache.dir();
        for p in [cache, dir.path(), &cache.join("..").join("x")] {
            assert!(inst.remove_copy(p).is_err(), "{}", p.display());
        }
    }
}
