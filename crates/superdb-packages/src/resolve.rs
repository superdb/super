use std::path::Path;
use std::sync::OnceLock;

use superdb_compiler::ast::ImportDecl;
use superdb_compiler::parser::{self, AST, Package, PackageFile};
use superdb_sio::goerr;

use crate::index::{Cache, Index};
use crate::manifest::Manifest;
use crate::path::{eval_symlinks, to_string};
use crate::semver::Constraint;
use crate::{Result, quote};

#[derive(Default)]
pub struct Resolver {
    cache: Option<Cache>,
    index: OnceLock<Result<Index>>,
}

/// Links the packages `a` imports from the cache in the user's SuperDB home
/// directory.
pub fn link(a: &mut AST) -> std::result::Result<(), parser::Error> {
    parser::link(a, &Resolver::default())
}

impl Resolver {
    /// Returns a resolver for the packages in `cache` or, if it's `None`, in
    /// the cache in the user's SuperDB home directory.
    pub fn new(cache: Option<Cache>) -> Resolver {
        Resolver {
            cache,
            index: OnceLock::new(),
        }
    }

    fn index(&self) -> Result<&Index> {
        let load = || match &self.cache {
            Some(cache) => cache.load_index(),
            None => Cache::open()?.load_index(),
        };
        self.index.get_or_init(load).as_ref().map_err(Clone::clone)
    }
}

impl parser::Resolver for Resolver {
    fn resolve(&self, name: &str, constraints: &[String]) -> Result<Package> {
        let ix = self.index()?;
        let cs = constraints
            .iter()
            .map(|s| Constraint::parse(s))
            .collect::<Result<Vec<_>>>()?;
        let Some(best) = ix.lookup(name, &cs) else {
            let installed = ix.select(name, &Constraint::default());
            if installed.is_empty() {
                return Err(format!(
                    "package {} is not installed (see super get)",
                    quote(name)
                ));
            }
            let versions: Vec<_> = installed.iter().map(|e| e.version.as_str()).collect();
            let imports: Vec<_> = cs
                .iter()
                .filter(|c| **c != Constraint::default())
                .map(|c| format!("{name}@{c}"))
                .collect();
            return Err(format!(
                "no installed version of package {} ({}) satisfies imports of {}",
                quote(name),
                versions.join(", "),
                imports.join(" and ")
            ));
        };
        // The package is named as installed, which differs from its
        // manifest's name if it was installed with "super get -as".
        Ok(Package {
            id: best.to_string(),
            name: best.name.clone(),
            version: best.version.clone(),
            ..load_package(Path::new(&best.path), !best.linked)?
        })
    }

    fn resolve_path(&self, imp: &ImportDecl, dir: &str) -> Result<Package> {
        let path = to_string(&Path::new(dir).join(&imp.path));
        let path = superdb_sio::uri::go_abs(&path);
        load_package(&eval_symlinks(Path::new(&path)), false)
    }
}

/// Reads the package in `dir`, which is an installed copy if `copied`.
pub(crate) fn load_package(dir: &Path, copied: bool) -> Result<Package> {
    let m = Manifest::read(dir)?;
    let files = m
        .script_paths(dir)?
        .iter()
        .map(|p| {
            let b = std::fs::read(p).map_err(|e| goerr::path_error("open", p, &e))?;
            let text =
                String::from_utf8(b).map_err(|e| format!("{}: {}", p.display(), e.utf8_error()))?;
            Ok(PackageFile {
                name: to_string(p),
                text,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Package {
        id: to_string(dir),
        name: m.short_name().to_string(),
        scope: m.name,
        version: m.version,
        dir: to_string(dir),
        copied,
        files,
    })
}

#[cfg(test)]
mod tests {
    use superdb_compiler::parser::Resolver as _;

    use super::*;
    use crate::testutil::*;
    use crate::{Entry, GetOptions, Installer};

    fn get(inst: &Installer, src: &Path, opts: &GetOptions) -> Entry {
        inst.get(&ctx(), str(src), opts).unwrap()
    }

    #[test]
    fn resolve() {
        let (_dir, inst) = installer();
        for v in ["1.0.0", "1.2.0", "2.0.0"] {
            let src = temp_geo(v, &format!("const V = '{v}'"));
            get(&inst, src.path(), &GetOptions::default());
        }
        let r = Resolver::new(Some(inst.cache.clone()));
        let resolve = |name: &str, cs: &[&str]| {
            r.resolve(name, &cs.iter().map(|c| c.to_string()).collect::<Vec<_>>())
        };
        for (constraints, version) in [
            (&[][..], "2.0.0"),
            (&[""], "2.0.0"),
            (&["1"], "1.2.0"),
            (&["1", "1.0"], "1.0.0"),
            (&["", "2.0.0"], "2.0.0"),
        ] {
            let pkg = resolve("geo", constraints).unwrap();
            assert_eq!(pkg.version, version, "{constraints:?}");
            assert_eq!(pkg.id, format!("geo@{version}"));
            let path = inst.cache.package_dir("geo", version);
            assert_eq!(
                pkg.files,
                [PackageFile {
                    name: str(&path.join("src").join("geo.spq")).into(),
                    text: format!("const V = '{version}'"),
                }]
            );
        }
        assert_eq!(
            resolve("geo", &["1", "2"]),
            Err(r#"no installed version of package "geo" (1.0.0, 1.2.0, 2.0.0) satisfies imports of geo@1 and geo@2"#.into())
        );
        assert_eq!(
            resolve("nope", &[]),
            Err(r#"package "nope" is not installed (see super get)"#.into())
        );
    }

    #[test]
    fn resolve_linked_under_another_name() {
        let (_dir, inst) = installer();
        let src = temp_geo("1.0.0", "");
        let opts = GetOptions {
            link: true,
            install_as: "g".into(),
            ..Default::default()
        };
        get(&inst, src.path(), &opts);
        let pkg = Resolver::new(Some(inst.cache)).resolve("g", &[]).unwrap();
        assert_eq!(pkg.name, "g");
        assert_eq!(pkg.scope, "acme.com/geo");
        assert!(!pkg.copied);
    }

    #[test]
    fn path_import() {
        let src = temp_geo("1.0.0", r#"import "../sub""#);
        write_files(
            src.path(),
            &[
                ("sub/package.sup", &manifest("sub", "1.0.0")),
                ("sub/src/sub.spq", ""),
            ],
        );
        let (_dir, inst) = installer();
        let link = |update, link| {
            let opts = GetOptions {
                update,
                link,
                ..Default::default()
            };
            get(&inst, src.path(), &opts);
            let mut a = parser::parse_text("import geo values 1").unwrap();
            parser::link(&mut a, &Resolver::new(Some(inst.cache.clone())))
                .map(|()| a.packages().len())
                .map_err(|e| e.to_string())
        };
        // An installed copy lacks the package it imports.
        let err = link(false, false).unwrap_err();
        assert!(
            err.starts_with(r#"installed package geo can't import "../sub" by path"#),
            "{err}"
        );
        assert_eq!(link(true, true), Ok(2));
        std::fs::remove_dir_all(src.path().join("sub")).unwrap();
        let err = link(true, true).unwrap_err();
        assert!(err.contains("no package.sup found"), "{err}");
    }
}
