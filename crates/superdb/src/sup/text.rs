//! The scopes and types a SUP text has declared, which its references to
//! types in scopes are resolved by.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::analyzer::{check_option_type, check_some_type, err, format_type, Analyzer};
use super::ast::{AstType, Decl, TypeName, Version};
use super::literal;
use super::parser::quote;
use crate::error::Result;
use crate::identity::{family_name, hash_prefix, hex, Claim, Def, Graph};
use crate::types::{NamedType, Type};
use crate::typevalue::{TV_ARRAY, TV_ERROR, TV_OPTION, TV_SET, TV_SUPER};

/// A scope, which is empty for a global type, and a name.
type Family = (Arc<str>, String);

#[derive(Default)]
pub(crate) struct Text {
    prefixes: HashMap<String, Arc<str>>,
    /// The versions declared of each type in a scope, each with the labels
    /// the text gives it.
    families: HashMap<Family, Vec<(Arc<NamedType>, Vec<u32>)>>,
}

impl Text {
    pub(crate) fn declare_scope(&mut self, prefix: &str, scope: &str) -> Result<()> {
        crate::scope::check_scope(scope)?;
        match self.prefixes.get(prefix) {
            Some(s) if **s != *scope => err(format!(
                "scope prefix {prefix} is already declared as {}",
                quote(s)
            )),
            Some(_) => Ok(()),
            None => {
                self.prefixes.insert(prefix.to_string(), scope.into());
                Ok(())
            }
        }
    }

    /// Returns the scope and name of `name`.
    fn family(&self, name: &TypeName) -> Result<Family> {
        let Some(prefix) = &name.prefix else {
            if name.version.is_some() {
                return err(format!(
                    "type {} has a version but no scope",
                    quote(&name.name)
                ));
            }
            return Ok(("".into(), name.name.clone()));
        };
        match self.prefixes.get(prefix) {
            Some(scope) => Ok((scope.clone(), name.name.clone())),
            // A global name with a dot in it.
            None if name.version.is_none() => Ok(("".into(), format!("{prefix}.{}", name.name))),
            None => err(format!("no such scope prefix: {}", quote(prefix))),
        }
    }

    /// The type in a scope that `version` of `family` refers to, if one has
    /// been declared.
    fn lookup(&self, family: &Family, version: Option<&Version>) -> Result<Option<Type>> {
        let versions = self.families.get(family).into_iter().flatten();
        let found: Vec<&Arc<NamedType>> = versions
            .filter(|(named, labels)| match version {
                None => true,
                Some(Version::Label(l)) => labels.contains(l),
                Some(Version::Hash(h)) => hex(identity(named)).starts_with(h.as_str()),
            })
            .map(|(named, _)| named)
            .collect();
        match found[..] {
            [] => Ok(None),
            [named] => Ok(Some(Type::Named(named.clone()))),
            _ => Err(ambiguous(family, version, &found)),
        }
    }

    pub(crate) fn resolve(&self, sctx: &crate::Context, name: &TypeName) -> Result<Type> {
        let family = self.family(name)?;
        if family.0.is_empty() {
            return match sctx.lookup_by_name(&family.1) {
                Some(t) => Ok(t),
                None => err(format!("no such type name: {}", quote(&family.1))),
            };
        }
        match self.lookup(&family, name.version.as_ref())? {
            Some(t) => Ok(t),
            None => err(format!(
                "no such type: {}",
                spelled(&family, name.version.as_ref())
            )),
        }
    }

    /// Whether `decls` declares a type in a scope.
    pub(crate) fn has_scoped(&self, decls: &[Decl]) -> bool {
        decls.iter().any(|d| match d {
            Decl::Type(name, _) => name.prefix.is_some() || name.version.is_some(),
            Decl::Scope(..) => false,
        })
    }

    fn insert(&mut self, family: Family, named: Arc<NamedType>, version: Option<&Version>) {
        let versions = self.families.entry(family).or_default();
        let i = match versions.iter().position(|(n, _)| *n == named) {
            Some(i) => i,
            None => {
                versions.push((named, Vec::new()));
                versions.len() - 1
            }
        };
        if let Some(Version::Label(l)) = version {
            if !versions[i].1.contains(l) {
                versions[i].1.push(*l);
            }
        }
    }
}

fn identity(named: &NamedType) -> &crate::identity::Identity {
    named.identity().expect("a scoped type's identity")
}

fn spelled(family: &Family, version: Option<&Version>) -> String {
    let name = family_name(&family.0, &family.1);
    match version {
        Some(v) => format!("{name}@{v}"),
        None => name,
    }
}

fn ambiguous(
    family: &Family,
    version: Option<&Version>,
    found: &[&Arc<NamedType>],
) -> crate::Error {
    let name = family_name("", &family.1);
    let mut names: Vec<String> = found
        .iter()
        .map(|n| {
            let hash = hash_prefix(identity(n), found.iter().map(|n| identity(n)));
            format!("{name}@h{hash}")
        })
        .collect();
    let last = names.pop().expect("types");
    crate::Error::Message(format!(
        "type {} is ambiguous: it is {} and {last}",
        spelled(family, version),
        names.join(", ")
    ))
}

type Key = (Family, Option<Version>);

/// The declarations before a value, at least one of which is of a type in a
/// scope.  Which version each declares isn't known until all of them have
/// been read, since they may refer to each other.
struct Block<'a> {
    graph: Graph,
    /// The first declaration spelled each way.
    exact: HashMap<Key, usize>,
    /// The first declaration of a version of each type.
    first: HashMap<Family, usize>,
    /// The references to declarations of the block.
    refs: HashSet<Key>,
    analyzer: &'a Analyzer<'a>,
}

impl Analyzer<'_> {
    /// Declares the types of `decls`, at least one of which is in a scope.
    pub(super) fn bind_block(&self, decls: &[Decl]) -> Result<()> {
        let mut b = Block {
            graph: Graph::new(self.sctx),
            exact: HashMap::new(),
            first: HashMap::new(),
            refs: HashSet::new(),
            analyzer: self,
        };
        let mut types = Vec::new();
        for decl in decls {
            let Decl::Type(name, typ) = decl else {
                continue;
            };
            let family = self.text.borrow().family(name)?;
            if let (true, Some(prefix)) = (family.0.is_empty(), &name.prefix) {
                return err(format!("no such scope prefix: {}", quote(prefix)));
            }
            let (mut labels, mut claim) = (Vec::new(), None);
            match &name.version {
                Some(Version::Label(l)) => labels.push(*l),
                Some(Version::Hash(h)) => claim = Some(Claim::Prefix(h.clone())),
                None => {}
            }
            let def = b.graph.declare(Def {
                scope: family.0.clone(),
                name: family.1.clone(),
                labels,
                claim,
            });
            let key = (family, name.version.clone());
            b.first.entry(key.0.clone()).or_insert(def);
            b.exact.entry(key.clone()).or_insert(def);
            types.push((def, key, typ));
        }
        for (def, _, typ) in &types {
            let node = b.convert(typ)?;
            b.graph.define(*def, node)?;
        }
        b.graph.finish()?;
        let mut declared = Vec::with_capacity(types.len());
        for (def, key, _) in types {
            let node = b.graph.named(def);
            let Type::Named(named) = b.graph.resolve(node)? else {
                unreachable!("not a named type")
            };
            if !key.0 .0.is_empty() {
                declared.push((key, named));
            }
        }
        let mut text = self.text.borrow_mut();
        // What a type's name alone means must not change.
        let mut bare: HashMap<&Family, &Arc<NamedType>> = HashMap::new();
        for ((family, version), named) in &declared {
            if version.is_some() {
                continue;
            }
            let earlier = text.families.get(family).into_iter().flatten();
            let same = earlier.map(|(n, _)| n).all(|n| n == named);
            if !same || *bare.entry(family).or_insert(named) != named {
                let name = spelled(family, None);
                return err(format!(
                    "type {name} redefined (label its versions, as in {}@2)",
                    family_name("", &family.1)
                ));
            }
        }
        let mut exact: HashMap<&Key, Vec<&Arc<NamedType>>> = HashMap::new();
        for (key, named) in &declared {
            let types = exact.entry(key).or_default();
            if !types.contains(&named) {
                types.push(named);
            }
            text.insert(key.0.clone(), named.clone(), key.1.as_ref());
        }
        for key in &b.refs {
            match exact.get(key) {
                Some(types) if types.len() > 1 => {
                    return Err(ambiguous(&key.0, key.1.as_ref(), types));
                }
                Some(_) => {}
                None => {
                    text.lookup(&key.0, None)?;
                }
            }
        }
        Ok(())
    }
}

impl Block<'_> {
    fn convert(&mut self, typ: &AstType) -> Result<usize> {
        crate::stack::grow(|| self.convert_inner(typ))
    }

    fn convert_inner(&mut self, typ: &AstType) -> Result<usize> {
        match typ {
            AstType::Record(fields) => {
                let mut out = Vec::with_capacity(fields.len());
                for f in fields {
                    let mut n = self.convert(&f.typ)?;
                    if f.opt {
                        let t = self.graph.finished(n);
                        t.map_or(Ok(()), check_some_type)?;
                        if !t.is_some_and(Type::is_option_type) {
                            n = self.graph.wrapped(TV_OPTION, n)?;
                        }
                    }
                    out.push((f.name.clone(), n));
                }
                self.graph.record(out)
            }
            AstType::Array(t) => self.wrapped(TV_ARRAY, t),
            AstType::Set(t) => self.wrapped(TV_SET, t),
            AstType::Error(t) => self.wrapped(TV_ERROR, t),
            AstType::Super(t) => self.wrapped(TV_SUPER, t),
            AstType::Option(t) => {
                let n = self.convert(t)?;
                let t = self.graph.finished(n);
                t.map_or(Ok(()), check_option_type)?;
                self.graph.wrapped(TV_OPTION, n)
            }
            AstType::Map(k, v) => {
                let k = self.convert(k)?;
                let v = self.convert(v)?;
                Ok(self.graph.map(k, v))
            }
            AstType::Union(types) => {
                let mut out = Vec::with_capacity(types.len());
                let mut seen: Vec<Type> = Vec::new();
                for t in types {
                    let n = self.convert(t)?;
                    if let Some(t) = self.graph.finished(n) {
                        if seen.contains(t) {
                            return err(format!("duplicate type in union: {}", format_type(t)));
                        }
                        seen.push(t.clone());
                    }
                    out.push(n);
                }
                self.graph.union(out)
            }
            AstType::TableRef(table, key) => {
                let Some(table) = literal::parse_uuid(table.as_bytes()) else {
                    return err(format!("invalid UUID format: {table}"));
                };
                let key = self.convert(key)?;
                Ok(self.graph.ref_type(table, key))
            }
            AstType::Name(name) => self.reference(name),
            t => {
                let t = self.analyzer.convert_type(t)?;
                Ok(self.graph.typ(t))
            }
        }
    }

    fn wrapped(&mut self, code: u8, t: &AstType) -> Result<usize> {
        let n = self.convert(t)?;
        self.graph.wrapped(code, n)
    }

    /// Adds a reference to a type.  One spelled as a declaration of the
    /// block means that declaration, and otherwise it means an earlier one.
    fn reference(&mut self, name: &TypeName) -> Result<usize> {
        let family = self.analyzer.text.borrow().family(name)?;
        let scoped = !family.0.is_empty();
        let key = (family, name.version.clone());
        let mut def = self.exact.get(&key);
        if def.is_none() && name.version.is_none() {
            def = self.first.get(&key.0);
        }
        if let Some(&def) = def {
            if scoped {
                self.refs.insert(key);
            }
            return Ok(self.graph.named(def));
        }
        let t = self.analyzer.convert_name(name)?;
        Ok(self.graph.typ(t))
    }
}
