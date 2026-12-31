//! Linking the packages that a query imports.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;

use superdb::Value;

use super::{AST, Error, convert_parse_errs, parse, parse_package, peg};
use crate::ast::{Decl, ImportDecl, Marshal};
use crate::srcfiles::List;

/// A package of declarations that a query may import.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Package {
    /// Identifies the package uniquely among the packages a [`Resolver`]
    /// returns (e.g., its name and version or its directory).
    pub id: String,
    pub name: String,
    /// The scope of the types that the package declares.
    pub scope: String,
    pub version: String,
    /// The package's directory or, if the package isn't on the file system
    /// (e.g., it was sent with a query), empty.
    pub dir: String,
    /// Whether `dir` is an installed copy of the package, which can't import
    /// by path since it has only the package's own files.
    pub copied: bool,
    pub files: Vec<PackageFile>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PackageFile {
    pub name: String,
    pub text: String,
}

pub trait Resolver {
    /// Returns the highest version of the package `name` that satisfies every
    /// constraint, where a constraint is a version prefix like "1" or "1.2"
    /// and the empty constraint is satisfied by any version.
    fn resolve(&self, name: &str, constraints: &[String]) -> Result<Package, String>;

    /// Returns the package imported by `imp`, whose path is relative to
    /// `dir`, the directory of the importing file (or, if empty, the current
    /// directory).
    fn resolve_path(&self, imp: &ImportDecl, dir: &str) -> Result<Package, String>;
}

/// A [`Resolver`] that a database shares among its queries.
pub type SharedResolver = Box<dyn Resolver + Send + Sync>;

#[derive(Clone, Debug)]
pub struct LinkedPackage {
    pub package: Package,
    pub decls: Vec<Decl>,
    /// The positions of the import declarations of the package.
    pub imports: Vec<i64>,
}

/// Bounds the passes over a query's imports, each of which starts over after
/// narrowing the version of a package.
const MAX_LINK_PASSES: usize = 100;

/// Loads the packages imported by the query of `a` and, transitively, by
/// those packages, using `r` to locate them.  The text of each package's
/// scripts is appended to `a`'s source files so errors in the scripts are
/// reported in terms of their files.  If a query or package imports a
/// package by name more than once, the version used must satisfy each
/// import's version constraint.  Linking is deterministic: given the same
/// packages, it appends the same text to `a`'s files in the same order.
pub fn link(a: &mut AST, r: &dyn Resolver) -> Result<(), Error> {
    if !may_import(a.files.text()) {
        return Ok(());
    }
    let imports = find_imports(&a.seq)?;
    if imports.is_empty() {
        return Ok(());
    }
    let mut known = HashMap::new();
    let mut err = None;
    for _ in 0..MAX_LINK_PASSES {
        let mut l = Linker {
            resolver: r,
            files: a.files.clone(),
            known: &known,
            constraints: HashMap::new(),
            packages: Vec::new(),
            by_name: HashMap::new(),
            changed: Vec::new(),
            roots: Vec::new(),
        };
        err = l.link(&imports).err();
        if l.changed.is_empty() {
            if let Some(err) = err {
                return Err(err);
            }
            l.check_cycles()?;
            a.files = l.files;
            a.packages = Arc::new(l.packages.into_iter().map(|p| p.linked).collect());
            return Ok(());
        }
        // Start over with the constraints that exclude versions loaded in
        // this pass.  Any error may be due to one of those versions.
        let next = l.remaining_constraints();
        if next == known {
            break;
        }
        known = next;
    }
    Err(err.unwrap_or_else(|| {
        Error::Link("cannot select package versions that satisfy every import".into())
    }))
}

/// Reports whether `text` contains the keyword import, without which a query
/// can't import a package.
pub fn may_import(text: &str) -> bool {
    text.char_indices().any(|(i, _)| {
        let chars = text[i..].chars().map(peg::go_to_lower);
        chars.take("import".len()).eq("import".chars())
    })
}

struct PackageNode {
    linked: LinkedPackage,
    by_path: bool,
    deps: Vec<usize>,
}

struct Linker<'a> {
    resolver: &'a dyn Resolver,
    files: List,
    /// The version constraints on each package from the previous pass.
    known: &'a HashMap<String, Vec<String>>,
    /// The version constraints on each package seen in this pass, each with
    /// the importing package or, for the query, `None`.
    constraints: HashMap<String, Vec<(String, Option<usize>)>>,
    packages: Vec<PackageNode>,
    by_name: HashMap<String, usize>,
    /// The packages whose version must change.
    changed: Vec<usize>,
    /// The packages that the query imports.
    roots: Vec<usize>,
}

impl Linker<'_> {
    /// Visits every import, even after an error, to find each package whose
    /// version must change, and returns the first error.
    fn link(&mut self, imports: &[ImportDecl]) -> Result<(), Error> {
        let mut result = Ok(());
        let mut queue: VecDeque<(ImportDecl, Option<usize>)> =
            imports.iter().map(|imp| (imp.clone(), None)).collect();
        while let Some((imp, from)) = queue.pop_front() {
            match self.import(&imp, from) {
                Ok(imports) => queue.extend(imports),
                Err(e) => result = result.and(Err(e)),
            }
        }
        result
    }

    /// Links `imp` and returns the imports of the package it imports if that
    /// package is new.
    fn import(
        &mut self,
        imp: &ImportDecl,
        from: Option<usize>,
    ) -> Result<Vec<(ImportDecl, Option<usize>)>, Error> {
        let loaded = self.packages.len();
        let i = self.resolve(imp, from)?;
        self.packages[i].linked.imports.push(imp.loc.pos());
        match from {
            Some(from) => self.packages[from].deps.push(i),
            None => self.roots.push(i),
        }
        if i < loaded {
            return Ok(Vec::new());
        }
        self.load(i)?;
        let imports = find_imports(&self.packages[i].linked.decls)?;
        Ok(imports.into_iter().map(|imp| (imp, Some(i))).collect())
    }

    /// Returns the constraints seen in this pass except those that apply only
    /// if a version that must change is selected.
    fn remaining_constraints(&self) -> HashMap<String, Vec<String>> {
        let mut out = HashMap::new();
        for (name, constraints) in &self.constraints {
            // A changed package's own dependencies may be why it must change.
            let this = self.by_name.get(name);
            let mut stays = vec![false; self.packages.len()];
            let mut stack: Vec<usize> = self.roots.clone();
            while let Some(i) = stack.pop() {
                if stays[i] || (self.changed.contains(&i) && this != Some(&i)) {
                    continue;
                }
                stays[i] = true;
                stack.extend(&self.packages[i].deps);
            }
            let mut kept = Vec::new();
            for (c, from) in constraints {
                if from.is_none_or(|i| stays[i]) && !kept.contains(c) {
                    kept.push(c.clone());
                }
            }
            if !kept.is_empty() {
                out.insert(name.clone(), kept);
            }
        }
        out
    }

    /// Returns the package that `imp` imports, which is the last if it's new.
    fn resolve(&mut self, imp: &ImportDecl, from: Option<usize>) -> Result<usize, Error> {
        if !imp.path.is_empty() {
            if let Some(i) = from
                && let from = &self.packages[i].linked.package
                && from.copied
            {
                let msg = format!(
                    "installed package {} can't import \"{}\" by path",
                    from.name, imp.path
                );
                return Err(self.error_at(imp, &msg));
            }
            let dir = self.dir_of(imp.loc.pos());
            let pkg = self
                .resolver
                .resolve_path(imp, &dir)
                .map_err(|e| self.error_at(imp, &e))?;
            if let Some(&i) = self.by_name.get(&pkg.name) {
                let id = &self.packages[i].linked.package.id;
                if *id != pkg.id {
                    let msg = format!(
                        "package \"{}\" is imported from both {id} and {}",
                        pkg.name, pkg.id
                    );
                    return Err(self.error_at(imp, &msg));
                }
                return Ok(i);
            }
            return Ok(self.add(pkg, true));
        }
        let name = &imp.name;
        let i = self.by_name.get(name).copied();
        if let Some(i) = i {
            let old = &self.packages[i];
            if old.by_path {
                let msg = format!(
                    "package \"{name}\" is imported both by name and from {}",
                    old.linked.package.id
                );
                return Err(self.error_at(imp, &msg));
            }
        }
        let constraints = self.constraints.entry(name.clone()).or_default();
        let resolved = constraints.iter().any(|(c, _)| *c == imp.version);
        constraints.push((imp.version.clone(), from));
        if let Some(i) = i
            && resolved
        {
            return Ok(i);
        }
        let mut seen: Vec<String> = Vec::new();
        for (c, _) in constraints {
            if !seen.contains(c) {
                seen.push(c.clone());
            }
        }
        let mut all = self.known.get(name).cloned().unwrap_or_default();
        all.extend(
            seen.iter()
                .filter(|c| !all.contains(c))
                .cloned()
                .collect::<Vec<_>>(),
        );
        // A known constraint may be from a version that's not selected in this
        // pass, so it can't cause an error.
        let pkg = self
            .resolver
            .resolve(name, &all)
            .or_else(|_| self.resolver.resolve(name, &seen))
            .map_err(|e| self.error_at(imp, &e))?;
        if let Some(i) = i {
            if self.packages[i].linked.package.id != pkg.id {
                self.changed.push(i);
            }
            return Ok(i);
        }
        if pkg.name != *name {
            let msg = format!("resolver returned package \"{}\" for \"{name}\"", pkg.name);
            return Err(self.error_at(imp, &msg));
        }
        Ok(self.add(pkg, false))
    }

    fn add(&mut self, package: Package, by_path: bool) -> usize {
        let i = self.packages.len();
        self.by_name.insert(package.name.clone(), i);
        self.packages.push(PackageNode {
            linked: LinkedPackage {
                package,
                decls: Vec::new(),
                imports: Vec::new(),
            },
            by_path,
            deps: Vec::new(),
        });
        i
    }

    fn dir_of(&self, pos: i64) -> String {
        let dir = Path::new(&self.files.file_of(pos).name).parent();
        dir.unwrap_or(Path::new("")).to_string_lossy().into_owned()
    }

    fn error_at(&self, imp: &ImportDecl, msg: &str) -> Error {
        let mut files = self.files.clone();
        files.add_error(msg, imp.loc.pos(), imp.loc.end());
        Error::Parse(files.error().unwrap_err())
    }

    /// Parses the scripts of package `i`, appending their text to the files.
    fn load(&mut self, i: usize) -> Result<(), Error> {
        let linked = &mut self.packages[i].linked;
        for f in &linked.package.files {
            let base = self.files.append(&f.name, &f.text);
            match parse_package(&f.text, base) {
                Ok(decls) => linked.decls.extend(decls),
                Err(errs) => {
                    // A query must have a statement, so a script that parses
                    // as a query but not as a script of a package has one.
                    let msg = if parse(&f.text).is_ok() {
                        "package scripts may contain only declarations"
                    } else {
                        "parse error"
                    };
                    return Err(Error::Parse(convert_parse_errs(
                        errs,
                        msg,
                        base,
                        &self.files,
                    )));
                }
            }
        }
        Ok(())
    }

    fn check_cycles(&self) -> Result<(), Error> {
        // Each package is on the stack with the number of its dependencies
        // visited so far.
        let mut done = vec![false; self.packages.len()];
        for i in 0..self.packages.len() {
            let mut stack = vec![(i, 0)];
            while let Some((i, next)) = stack.last_mut() {
                let deps = &self.packages[*i].deps;
                if done[*i] || *next == deps.len() {
                    done[*i] = true;
                    stack.pop();
                    continue;
                }
                let dep = deps[*next];
                *next += 1;
                if let Some(k) = stack.iter().position(|(i, _)| *i == dep) {
                    let names: Vec<&str> = stack[k..]
                        .iter()
                        .map(|(i, _)| *i)
                        .chain([dep])
                        .map(|i| self.packages[i].linked.package.name.as_str())
                        .collect();
                    return Err(Error::Link(format!("import cycle: {}", names.join(" -> "))));
                }
                stack.push((dep, 0));
            }
        }
        Ok(())
    }
}

fn find_imports(nodes: &impl Marshal) -> Result<Vec<ImportDecl>, Error> {
    // Every AST node has a kind in its marshaled form, so walk that form
    // rather than every node type, with a stack rather than recursion since
    // a query may nest deeply.
    let val = nodes.marshal();
    let mut out = Vec::new();
    let mut stack = vec![&val];
    while let Some(v) = stack.pop() {
        match v.under() {
            Value::Record(fields) => {
                if let Some((_, Value::String(kind))) = fields.first()
                    && kind == "ImportDecl"
                {
                    out.push(superdb::from_value(v).map_err(|e| Error::Link(e.to_string()))?);
                    continue;
                }
                stack.extend(fields.iter().rev().map(|(_, v)| v));
            }
            Value::Array(_, elems) => stack.extend(elems.iter().rev()),
            _ => {}
        }
    }
    Ok(out)
}

/// A [`Resolver`] for packages that were located elsewhere, e.g., by a client
/// that sends them with a query.
#[derive(Clone, Debug, Default)]
pub struct Bundle {
    pub packages: HashMap<String, Package>,
    /// The packages imported by path, keyed by the position of their import
    /// declarations.
    pub paths: HashMap<i64, Package>,
}

impl Resolver for Bundle {
    fn resolve(&self, name: &str, _: &[String]) -> Result<Package, String> {
        self.packages
            .get(name)
            .cloned()
            .ok_or_else(|| format!("package \"{name}\" not found"))
    }

    fn resolve_path(&self, imp: &ImportDecl, _: &str) -> Result<Package, String> {
        self.paths
            .get(&imp.loc.pos())
            .cloned()
            .ok_or_else(|| format!("package \"{}\" not found", imp.path))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::parser::{parse_files, parse_text};
    use crate::srcfiles::Input;

    /// Resolves names from tuples of name, version and script, where
    /// a constraint matches a version it's a prefix of, and paths from tuples
    /// of the importing directory, the path and the package.
    #[derive(Default)]
    struct TestResolver {
        packages: Vec<(&'static str, &'static str, &'static str)>,
        paths: Vec<(&'static str, &'static str, Package)>,
        dirs: RefCell<Vec<String>>,
    }

    fn packages(packages: &[(&'static str, &'static str, &'static str)]) -> TestResolver {
        TestResolver {
            packages: packages.to_vec(),
            ..Default::default()
        }
    }

    fn package(id: &str, name: &str, file: &str, text: &str) -> Package {
        Package {
            id: id.into(),
            name: name.into(),
            files: vec![PackageFile {
                name: file.into(),
                text: text.into(),
            }],
            ..Default::default()
        }
    }

    impl Resolver for TestResolver {
        fn resolve(&self, name: &str, constraints: &[String]) -> Result<Package, String> {
            self.packages
                .iter()
                .filter(|(n, v, _)| *n == name && constraints.iter().all(|c| v.starts_with(c)))
                .max_by_key(|(_, v, _)| *v)
                .map(|(_, v, text)| Package {
                    version: v.to_string(),
                    ..package(
                        &format!("{name}@{v}"),
                        name,
                        &format!("{name}/src/main.spq"),
                        text,
                    )
                })
                .ok_or_else(|| format!("no version of {name} satisfies {constraints:?}"))
        }

        fn resolve_path(&self, imp: &ImportDecl, dir: &str) -> Result<Package, String> {
            self.dirs.borrow_mut().push(dir.to_string());
            self.paths
                .iter()
                .find(|(d, p, _)| *d == dir && *p == imp.path)
                .map(|(_, _, pkg)| pkg.clone())
                .ok_or_else(|| format!("no package at {}", imp.path))
        }
    }

    fn try_link(query: &str, r: &dyn Resolver) -> Result<AST, String> {
        let mut a = parse_text(query).unwrap();
        link(&mut a, r).map_err(|e| e.to_string())?;
        Ok(a)
    }

    fn package_ids(a: &AST) -> Vec<&str> {
        a.packages().iter().map(|p| p.package.id.as_str()).collect()
    }

    #[test]
    fn appends_package_files() {
        let r = packages(&[
            ("geo", "1.0.0", "import util\nconst R = 6371\n"),
            ("util", "1.0.0", "fn twice(x): x*2"),
        ]);
        let a = try_link("import geo\nvalues geo.R", &r).unwrap();
        assert_eq!(package_ids(&a), ["geo@1.0.0", "util@1.0.0"]);
        assert_eq!(
            a.files().text(),
            "import geo\nvalues geo.R\nimport util\nconst R = 6371\nfn twice(x): x*2"
        );
        // Locations are relative to the files of a.
        let [Decl::ImportDecl(util), Decl::ConstDecl(c)] = &*a.packages()[0].decls else {
            panic!("{:?}", a.packages()[0].decls);
        };
        let loc = c.name.loc;
        assert_eq!(
            &a.files().text()[loc.pos() as usize..=loc.end() as usize],
            "R"
        );
        assert_eq!(a.files().file_of(c.loc.pos()).name, "geo/src/main.spq");
        assert_eq!(a.package_index(util), Some(1));
        let geo = find_imports(a.parsed()).unwrap();
        assert_eq!(a.package_index(&geo[0]), Some(0));
    }

    #[test]
    fn no_imports() {
        let a = try_link("values 1, 'import'", &TestResolver::default()).unwrap();
        assert!(a.packages().is_empty());
        assert_eq!(a.files().text(), "values 1, 'import'");
    }

    #[test]
    fn selects_shared_version() {
        let r = packages(&[
            ("a", "1.0.0", "const V = 1"),
            ("a", "2.0.0", "const V = 2"),
            ("b", "1.0.0", "import a@1"),
        ]);
        let a = try_link("import a\nimport b\nvalues a.V", &r).unwrap();
        assert_eq!(package_ids(&a), ["a@1.0.0", "b@1.0.0"]);
        assert_eq!(
            a.files().text(),
            "import a\nimport b\nvalues a.V\nconst V = 1\nimport a@1"
        );
        let err = try_link("import a@2\nimport b\nvalues 1", &r).unwrap_err();
        assert!(
            err.contains(r#"no version of a satisfies ["2", "1"]"#),
            "{err}"
        );
        assert!(err.contains("b/src/main.spq"), "{err}");
    }

    #[test]
    fn drops_constraints_of_unselected_versions() {
        let r = packages(&[
            ("a", "1.0.0", "import b@1"),
            ("a", "2.0.0", "import b@2 import x"),
            ("b", "1.0.0", ""),
            ("b", "2.0.0", ""),
            ("c", "1.0.0", "import a@1"),
            ("d", "1.0.0", "import c"),
            ("x", "1.0.0", "import b@3"),
        ]);
        let ids = |query: &str| {
            let a = try_link(query, &r).unwrap();
            let mut ids: Vec<_> = package_ids(&a).iter().map(|s| s.to_string()).collect();
            ids.sort();
            ids
        };
        let want = ["a@1.0.0", "b@1.0.0", "c@1.0.0"];
        assert_eq!(ids("import a import c values 1"), want);
        assert_eq!(ids("import c import a values 1"), want);
        // The conflict over b is found before the constraint on a.
        assert_eq!(ids("import a import b@1 import c values 1"), want);
        assert_eq!(
            ids("import a import b@1 import d values 1"),
            ["a@1.0.0", "b@1.0.0", "c@1.0.0", "d@1.0.0"]
        );
        // Conflicts that remain are errors.
        let err = try_link("import a import b@2 import c values 1", &r).unwrap_err();
        assert!(
            err.contains(r#"no version of b satisfies ["2", "1"]"#),
            "{err}"
        );
        let err = try_link("import a import a@2 import c values 1", &r).unwrap_err();
        assert!(err.contains("no version of"), "{err}");
    }

    #[test]
    fn cycle() {
        let r = packages(&[("a", "1.0.0", "import b"), ("b", "1.0.0", "import a")]);
        assert_eq!(
            try_link("import a\nvalues 1", &r).err(),
            Some("import cycle: a -> b -> a".into())
        );
    }

    #[test]
    fn statement_in_package() {
        let r = packages(&[("a", "1.0.0", "const X = 1\nvalues 2\n")]);
        let err = try_link("import a\nvalues 1", &r).unwrap_err();
        let msg =
            "package scripts may contain only declarations in a/src/main.spq at line 2, column 1";
        assert!(err.contains(msg), "{err}");
    }

    #[test]
    fn path_import() {
        let geo = package("/x/geo", "geo", "/x/geo/src/a.spq", "const A = 1");
        let r = TestResolver {
            paths: vec![("", "../geo", geo.clone()), ("", "../x/geo", geo)],
            ..packages(&[("geo", "1.0.0", "")])
        };
        let query = "import \"../geo\" as g; import \"../x/geo\"\nvalues g.A";
        assert_eq!(package_ids(&try_link(query, &r).unwrap()), ["/x/geo"]);
        let err = try_link("import \"../geo\"\nimport geo\nvalues 1", &r).unwrap_err();
        let msg = r#"package "geo" is imported both by name and from /x/geo"#;
        assert!(err.contains(msg), "{err}");
    }

    #[test]
    fn path_import_dir() {
        let r = TestResolver {
            paths: vec![
                (
                    "lib",
                    "./a",
                    package("a", "a", "/pkgs/a/src/main.spq", "import \"./b\""),
                ),
                (
                    "/pkgs/a/src",
                    "./b",
                    package("b", "b", "/main.spq", "import \"./c\""),
                ),
                ("/", "./c", package("c", "c", "c.spq", "")),
            ],
            ..Default::default()
        };
        let mut a = parse_files(&[
            Input::Plain {
                name: "lib/defs.spq".into(),
                text: "import \"./a\"".into(),
            },
            Input::Plain {
                name: String::new(),
                text: "values 1".into(),
            },
        ])
        .unwrap();
        link(&mut a, &r).unwrap();
        assert_eq!(*r.dirs.borrow(), ["lib", "/pkgs/a/src", "/"]);
    }

    #[test]
    fn imports_with_dotted_capital_i() {
        // The parser's case folding makes this the keyword.
        assert!(may_import("\u{130}mport geo"));
        assert!(may_import("x IMPORT"));
        assert!(!may_import("impor"));
    }
}
