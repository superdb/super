//! The declarations of named types that a formatter has written, and how
//! it refers to the types.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::formatter::{quoted_name, quoted_string, Fmt, Ty};
use super::lexer;
use crate::identity::{hash_prefix, Identity};
use crate::types::{label_count, NamedType, Primitive, Type};

/// A version of a type in a scope.
struct Version {
    named: Arc<NamedType>,
    /// The labels it's been declared with, in order.
    labels: Vec<u32>,
}

impl Version {
    fn identity(&self) -> &Identity {
        self.named.identity().expect("a scoped type's identity")
    }
}

type Family = (Arc<str>, String);

fn family(n: &NamedType) -> Family {
    (n.scope().into(), n.name().to_string())
}

/// Whether the values of a named type may hold type values, once its
/// definition has been walked.
type Holds = Option<bool>;

#[derive(Default)]
pub(super) struct Decls {
    globals: HashMap<String, Holds>,
    scoped: HashMap<Identity, Holds>,
    families: HashMap<Family, Vec<Version>>,
    /// The prefix declared for each scope.
    prefixes: HashMap<Arc<str>, String>,
    taken: HashSet<String>,
    /// The number of labels types had when the types in `walked` were last
    /// looked at for new ones.
    label_count: u64,
    walked: HashSet<(u64, u32)>,
    /// The types to declare before the next value, each after the types it
    /// refers to unless it's recursive.
    pending: Vec<Arc<NamedType>>,
    /// Set when a type is found inside its own definition.
    looped: bool,
    /// How the declarations being written refer to the types they declare.
    block: HashMap<Identity, String>,
    /// How references are spelled until the next declaration.
    spelled: HashMap<Identity, String>,
}

impl Decls {
    /// Readies for the types of another value.
    pub(super) fn start(&mut self) {
        let count = label_count();
        if count != self.label_count {
            self.label_count = count;
            self.walked.clear();
        }
    }

    /// Enters `n` as a type to declare, and the types it refers to, unless
    /// they've been declared.  Returns whether its values may hold type
    /// values.
    pub(super) fn named(&mut self, n: &Arc<NamedType>) -> bool {
        let holds = if n.scope().is_empty() {
            self.globals.get(n.name())
        } else {
            self.scoped.get(n.identity().expect("identity"))
        };
        let (new, holds) = (holds.is_none(), holds.copied());
        if let Some(holds) = holds {
            let Some(holds) = holds else {
                self.looped = true;
                return false;
            };
            // If types have been given labels, there may be some to declare.
            if self.label_count == 0 || !self.walked.insert((n.ctx(), n.id())) {
                return holds;
            }
        }
        if new {
            self.set_holds(n, None);
            self.walked.insert((n.ctx(), n.id()));
        }
        let outer = std::mem::take(&mut self.looped);
        let mut has = self.types(Ty::of_type(n.inner()));
        match holds.flatten() {
            Some(holds) => has = holds,
            // What it found may depend on a type that's still being walked.
            None => self.set_holds(n, Some(has || self.looped)),
        }
        self.looped |= outer;
        if new || (!n.scope().is_empty() && !self.new_labels(n).is_empty()) {
            self.pending.push(n.clone());
        }
        has
    }

    fn set_holds(&mut self, n: &NamedType, holds: Holds) {
        if n.scope().is_empty() {
            self.globals.insert(n.name().to_string(), holds);
        } else {
            self.scoped.insert(*n.identity().expect("identity"), holds);
        }
    }

    fn version(&self, n: &NamedType) -> Option<&Version> {
        let versions = self.families.get(&family(n))?;
        versions.iter().find(|v| Some(v.identity()) == n.identity())
    }

    /// The labels of `n` that it hasn't been declared with.
    fn new_labels(&self, n: &NamedType) -> Vec<u32> {
        let mut labels = n.labels();
        if let Some(v) = self.version(n) {
            labels.retain(|l| v.labels.binary_search(l).is_err());
        }
        labels
    }

    /// Go's `StreamFormatter.formatTypeDecls`: enters the named types in
    /// `ty`, and returns whether values of `ty` may hold type values.
    pub(super) fn types(&mut self, ty: Ty) -> bool {
        crate::stack::grow(|| match ty {
            Ty::Prim(p) => p == Primitive::Type,
            Ty::Named(n) => self.named(n),
            Ty::Ref(r) => self.types(Ty::of_type(&r.1)),
            Ty::Rec(fields) => {
                let mut has = false;
                for (_, v) in fields {
                    has |= self.types(Ty::of(v));
                }
                has
            }
            Ty::Err(x) => self.types(Ty::of(x)),
            Ty::Arr(t) | Ty::Set(t) | Ty::Opt(t) | Ty::Sup(t) => self.types(Ty::of_type(t)),
            Ty::Map(k, v) => self.types(Ty::of_type(k)) | self.types(Ty::of_type(v)),
            Ty::T(t) => match t {
                Type::Primitive(_) | Type::Named(_) | Type::Ref(_) => self.types(Ty::of_type(t)),
                Type::Record(fields) => {
                    let mut has = false;
                    for f in fields.iter() {
                        has |= self.types(Ty::of_type(&f.ty));
                    }
                    has
                }
                Type::Array(t)
                | Type::Set(t)
                | Type::Error(t)
                | Type::Super(t)
                | Type::Option(t) => self.types(Ty::of_type(t)),
                Type::Union(types) => {
                    let mut has = false;
                    for t in types.iter() {
                        has |= self.types(Ty::of_type(t));
                    }
                    has
                }
                Type::Map(kv) => self.types(Ty::of_type(&kv.0)) | self.types(Ty::of_type(&kv.1)),
                Type::Enum(_) | Type::Decimal(_) => false,
            },
        })
    }

    /// Returns the declarations to write for the types entered: a line of
    /// each scope, and the names to declare each type by.
    #[allow(clippy::type_complexity)]
    fn declare(&mut self, space: &str) -> (Vec<String>, Vec<(Arc<NamedType>, Vec<String>)>) {
        let pending = std::mem::take(&mut self.pending);
        self.spelled.clear();
        let mut scopes = Vec::new();
        let mut decls = Vec::with_capacity(pending.len());
        // How many types of a family are declared here with a label.
        let mut uses: HashMap<(Family, u32), usize> = HashMap::new();
        for n in pending {
            if n.scope().is_empty() {
                decls.push((n, Vec::new(), false));
                continue;
            }
            let family = family(&n);
            if !self.prefixes.contains_key(&family.0) {
                let prefix = self.new_prefix(&family.0);
                let scope = quoted_string(&family.0);
                scopes.push(format!("scope {prefix}{space}={space}{scope}"));
                self.prefixes.insert(family.0.clone(), prefix);
            }
            let labels = self.new_labels(&n);
            for &l in &labels {
                *uses.entry((family.clone(), l)).or_default() += 1;
            }
            let versions = self.families.entry(family).or_default();
            let first = versions.is_empty();
            match versions
                .iter_mut()
                .find(|v| Some(v.identity()) == n.identity())
            {
                Some(v) => {
                    v.labels.extend(&labels);
                    v.labels.sort_unstable();
                }
                None => versions.push(Version {
                    named: n.clone(),
                    labels: labels.clone(),
                }),
            }
            decls.push((n, labels, first));
        }
        let mut out = Vec::with_capacity(decls.len());
        for (n, labels, first) in decls {
            if n.scope().is_empty() {
                let name = quoted_name(n.name());
                out.push((n, vec![name]));
                continue;
            }
            let family = family(&n);
            let mut names = Vec::new();
            // The declarations here refer to the type by the first name.
            let alone = |l: &u32| uses[&(family.clone(), *l)] == 1;
            if !labels.first().map_or(first, alone) {
                names.push(self.by_hash(&n));
            } else if labels.is_empty() {
                names.push(self.family_ref(&n));
            }
            for l in labels {
                names.push(format!("{}@{l}", self.family_ref(&n)));
            }
            self.block
                .insert(*n.identity().expect("identity"), names[0].clone());
            out.push((n, names));
        }
        (scopes, out)
    }

    fn new_prefix(&mut self, scope: &str) -> String {
        let base = prefix(scope);
        let mut p = base.clone();
        let mut i = 2;
        while !self.taken.insert(p.clone()) {
            p = format!("{base}{i}");
            i += 1;
        }
        p
    }

    fn family_ref(&self, n: &NamedType) -> String {
        format!("{}.{}", self.prefixes[n.scope()], quoted_name(n.name()))
    }

    fn by_hash(&self, n: &NamedType) -> String {
        let versions = self.families[&family(n)].iter().map(Version::identity);
        let hash = hash_prefix(n.identity().expect("identity"), versions);
        format!("{}@h{hash}", self.family_ref(n))
    }

    /// How to refer to `n`, a type in a scope, or `None` if it hasn't been
    /// declared.
    pub(super) fn spell(&mut self, n: &NamedType) -> Option<&str> {
        let identity = n.identity()?;
        if self.block.contains_key(identity) {
            return self.block.get(identity).map(String::as_str);
        }
        if !self.spelled.contains_key(identity) {
            let v = self.version(n)?;
            let versions = &self.families[&family(n)];
            let alone = |l: &&u32| {
                let has = |v: &&Version| v.labels.binary_search(l).is_ok();
                versions.iter().filter(has).count() == 1
            };
            let s = if versions.len() == 1 {
                self.family_ref(n)
            } else if let Some(l) = v.labels.iter().find(alone) {
                format!("{}@{l}", self.family_ref(n))
            } else {
                self.by_hash(n)
            };
            self.spelled.insert(*identity, s);
        }
        self.spelled.get(identity).map(String::as_str)
    }
}

/// The prefix to declare for `scope` if it isn't taken.
fn prefix(scope: &str) -> String {
    let last = if scope.starts_with("urn:") {
        "scope"
    } else {
        match scope.rsplit_once('/') {
            Some((_, last)) => last,
            None => scope.split('.').next().unwrap_or(scope),
        }
    };
    let mut p: String = last
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let reserved = Primitive::from_name(&p).is_some()
        || matches!(
            p.as_str(),
            "decimal"
                | "enum"
                | "error"
                | "false"
                | "map"
                | "option"
                | "ref"
                | "set"
                | "some"
                | "super"
                | "true"
                | "type"
        );
    if reserved || !lexer::is_identifier(&p) {
        p.insert(0, '_');
    }
    p
}

/// Writes the declarations of the types entered in the formatter's `Decls`,
/// each on a line of its own.
pub(super) fn write_decls(f: &mut Fmt) {
    let Some(d) = f.decls.as_mut().filter(|d| !d.pending.is_empty()) else {
        return;
    };
    let space = if f.tab != 0 { " " } else { "" };
    let (scopes, types) = d.declare(space);
    for s in scopes {
        f.build(&s);
        f.build("\n");
    }
    for (n, names) in types {
        for name in names {
            f.build("type ");
            f.build(&name);
            f.build(space);
            f.build("=");
            f.build(space);
            f.ty(0, Ty::of_type(n.inner()), false);
            f.build("\n");
        }
    }
    if let Some(d) = f.decls.as_mut() {
        d.block.clear();
    }
}
