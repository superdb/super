//! The identities of named types, and the definition of named types that
//! may be recursive and whose names may have several versions.
//!
//! The identity of a named type is a hash of its scope, name and
//! definition, all the way down.  The book's description of the data model
//! has the encoding that's hashed.
//!
//! In a scope, a name may have many types, so a reader can't look up a type
//! by name before it has the type's definition, as it does for a global
//! type.  So a reader builds the definitions of types that aren't finished
//! as a [`Graph`], which finishes them in a [`Context`] once their
//! definitions are complete: each cycle of types after the types it refers
//! to, as each cycle's identities depend on theirs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::context::Context;
use crate::error::{Error, Result};
use crate::types::{Field, NamedType, Primitive, Type};
use crate::typevalue::{
    TV_ARRAY, TV_DECIMAL, TV_ENUM, TV_ERROR, TV_MAP, TV_OPTION, TV_RECORD, TV_REF, TV_SET,
    TV_SUPER, TV_UNION,
};
use crate::varint::{put_name, put_uvarint};

/// The identity of a named type.
pub(crate) type Identity = [u8; 16];

const IDENTITY_CONTEXT: &str = "superdb.ai 2026-12 named type identity v1";
const CYCLE_CONTEXT: &str = "superdb.ai 2026-12 named type cycle v1";

/// The codes of named types in a definition, which follow those of type
/// values and are never written to data.
const PINNED: u8 = 63;
const CYCLE_MEMBER: u8 = 64;

/// How many more types than names a cycle may have.
const MAX_EXTRA_VERSIONS: usize = 256;

/// The longest encoding of a definition.  A type whose parts are shared at
/// each level is small in a typedefs table but takes time and memory
/// exponential in its depth to encode.
const MAX_DEFINITION: usize = 1 << 24;

/// A named type of a cycle being worked on.
#[derive(Clone)]
enum Member {
    /// A type of the graph that isn't finished.
    Def(usize),
    /// A type of the context.
    Named(Arc<NamedType>),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Def(usize),
    /// A type ID in the context.
    Named(u32),
}

impl Member {
    fn key(&self) -> Key {
        match self {
            Member::Def(d) => Key::Def(*d),
            Member::Named(n) => Key::Named(n.id()),
        }
    }
}

type Ranks = HashMap<Key, usize>;

/// A part of the definition of a type that isn't finished.
enum Node {
    Type(Type),
    Record(Vec<(String, usize)>),
    /// An array, set, error, super or option type, by its type value code.
    Wrapped(u8, usize),
    Map(usize, usize),
    Union(Vec<usize>),
    Ref([u8; 16], usize),
    /// The type of an optional field declared with a type that may be an
    /// option type, once it's finished, which isn't wrapped in another.
    /// [`Graph::finish`] replaces it.
    Optional(usize),
    /// A named type of the graph.
    Named(usize),
}

/// What a type is under its named and ref types, as far as options care.
#[derive(Clone, Copy, PartialEq)]
enum Under {
    Option,
    /// `missing` or `none`.
    Nothing,
    Other,
}

/// What the source of a named type says its identity is.
pub(crate) enum Claim {
    Identity(Identity),
    /// The start of the identity in hex.
    Prefix(String),
}

/// A named type to be defined.
pub(crate) struct Def {
    /// The scope, or the empty string for a global type.
    pub(crate) scope: Arc<str>,
    pub(crate) name: String,
    pub(crate) labels: Vec<u32>,
    pub(crate) claim: Option<Claim>,
}

/// Named types being defined in a context, and the parts of their
/// definitions.  A part that refers to no unfinished named type is made in
/// the context as it's added.
pub(crate) struct Graph {
    sctx: Context,
    /// Whether an option of a global option type is an error.  SUP and
    /// SuperSQL can define one by accident, when a global type refers to one
    /// declared after it, so BSUP that has one must be readable.
    strict: bool,
    nodes: Vec<Node>,
    defs: Vec<Def>,
    /// The definition of each named type, once it's known.
    inner: Vec<Option<usize>>,
    /// Each named type, once it's finished.
    types: Vec<Option<Type>>,
}

/// What `t` is, and whether that's by way of a global type.  A type of a
/// cycle being defined, which [`Graph::resolve_options`] has checked, may not
/// be bound yet.
fn under(mut t: &Type) -> (Under, bool) {
    let mut global = false;
    let found = loop {
        t = match t {
            Type::Named(n) => {
                global |= n.scope().is_empty();
                match n.try_inner() {
                    Some(inner) => inner,
                    None => break Under::Other,
                }
            }
            Type::Ref(r) => &r.1,
            Type::Option(_) => break Under::Option,
            t if *t == Type::MISSING || *t == Type::NONE => break Under::Nothing,
            _ => break Under::Other,
        }
    };
    (found, global)
}

impl Graph {
    pub(crate) fn new(sctx: &Context, strict: bool) -> Graph {
        Graph {
            sctx: sctx.clone(),
            strict,
            nodes: Vec::new(),
            defs: Vec::new(),
            inner: Vec::new(),
            types: Vec::new(),
        }
    }

    fn push(&mut self, n: Node) -> usize {
        self.nodes.push(n);
        self.nodes.len() - 1
    }

    pub(crate) fn typ(&mut self, t: Type) -> usize {
        self.push(Node::Type(t))
    }

    /// The type that `node` is, unless it refers to an unfinished type.
    pub(crate) fn finished(&self, node: usize) -> Option<&Type> {
        match &self.nodes[node] {
            Node::Type(t) => Some(t),
            Node::Named(d) => self.types[*d].as_ref(),
            _ => None,
        }
    }

    /// The types that `nodes` are, unless one refers to an unfinished type.
    fn all_finished(&self, nodes: &[usize]) -> Option<Vec<Type>> {
        nodes.iter().map(|&n| self.finished(n).cloned()).collect()
    }

    pub(crate) fn record(&mut self, fields: Vec<(String, usize)>) -> Result<usize> {
        let nodes: Vec<usize> = fields.iter().map(|f| f.1).collect();
        if let Some(types) = self.all_finished(&nodes) {
            let fields = fields.into_iter().zip(types);
            let fields = fields.map(|((n, _), t)| Field::new(n, t)).collect();
            let t = self.sctx.lookup_type_record(fields)?;
            return Ok(self.typ(t));
        }
        Ok(self.push(Node::Record(fields)))
    }

    /// Adds the type of kind `code`, a type value code, that wraps `node`.
    pub(crate) fn wrapped(&mut self, code: u8, node: usize) -> Result<usize> {
        if let Some(t) = self.finished(node).cloned() {
            let t = self.wrap(code, &t)?;
            return Ok(self.typ(t));
        }
        Ok(self.push(Node::Wrapped(code, node)))
    }

    fn wrap(&self, code: u8, t: &Type) -> Result<Type> {
        Ok(match code {
            TV_ARRAY => self.sctx.lookup_type_array(t),
            TV_SET => self.sctx.lookup_type_set(t),
            TV_ERROR => self.sctx.lookup_type_error(t),
            TV_SUPER => self.sctx.lookup_type_super(t)?,
            TV_OPTION => {
                self.check_option(under(t))?;
                self.sctx.try_lookup_type_option(t)?
            }
            _ => unreachable!("type value code {code}"),
        })
    }

    /// Adds the type of an optional field declared with the type `node`:
    /// `node` if it's an option type, and an option of it if not.
    pub(crate) fn optional(&mut self, node: usize) -> Result<usize> {
        match self.finished(node).map(under) {
            Some((Under::Option, _)) => Ok(node),
            Some(_) => self.wrapped(TV_OPTION, node),
            None => Ok(self.push(Node::Optional(node))),
        }
    }

    /// Replaces each [`Node::Optional`], and checks the types in options that
    /// weren't finished when the options were added.
    fn resolve_options(&mut self) -> Result<()> {
        let mut known = HashMap::new();
        let mut options = HashMap::new();
        for i in 0..self.nodes.len() {
            match self.nodes[i] {
                Node::Wrapped(TV_OPTION, n) => self.check_option(self.under(n, &mut known))?,
                Node::Optional(n) => {
                    let u = self.under(n, &mut known);
                    if u.0 != Under::Option {
                        self.check_option(u)?;
                    }
                    options.insert(i, (n, u.0));
                }
                _ => {}
            }
        }
        if options.is_empty() {
            return Ok(());
        }
        for (&i, &(n, _)) in &options {
            self.nodes[i] = Node::Wrapped(TV_OPTION, n);
        }
        for node in &mut self.nodes {
            if let Node::Record(fields) = node {
                for (_, f) in fields {
                    if let Some(&(n, Under::Option)) = options.get(f) {
                        *f = n;
                    }
                }
            }
        }
        Ok(())
    }

    /// Returns an error if there's no option of a type that's `under`.
    fn check_option(&self, (under, global): (Under, bool)) -> Result<()> {
        let what = match under {
            Under::Other => return Ok(()),
            _ if global && !self.strict => return Ok(()),
            Under::Option => "an option type",
            Under::Nothing => "missing or none",
        };
        Err(Error::msg(format!("option some type cannot be {what}")))
    }

    /// Like the function [`under`], for a node all of whose named types are
    /// defined.  `known` has the answers so far.
    fn under(&self, node: usize, known: &mut HashMap<usize, (Under, bool)>) -> (Under, bool) {
        let mut path = Vec::new();
        let mut n = node;
        let found = loop {
            if let Some(&u) = known.get(&n) {
                break u;
            }
            if let Some(t) = self.finished(n) {
                break under(t);
            }
            // Until it's found, for names bound only to each other.
            known.insert(n, (Under::Other, false));
            path.push(n);
            n = match &self.nodes[n] {
                Node::Wrapped(TV_OPTION, _) | Node::Optional(_) => break (Under::Option, false),
                Node::Ref(_, n) => *n,
                Node::Named(d) => self.inner[*d].expect("definition"),
                _ => break (Under::Other, false),
            };
        };
        let (found, mut global) = found;
        for n in path.into_iter().rev() {
            global |= matches!(&self.nodes[n], Node::Named(d) if self.defs[*d].scope.is_empty());
            known.insert(n, (found, global));
        }
        (found, global)
    }

    pub(crate) fn map(&mut self, key: usize, val: usize) -> usize {
        if let Some(t) = self.all_finished(&[key, val]) {
            let t = self.sctx.lookup_type_map(&t[0], &t[1]);
            return self.typ(t);
        }
        self.push(Node::Map(key, val))
    }

    pub(crate) fn union(&mut self, members: Vec<usize>) -> Result<usize> {
        if let Some(types) = self.all_finished(&members) {
            let t = self.lookup_union(&types)?;
            return Ok(self.typ(t));
        }
        Ok(self.push(Node::Union(members)))
    }

    fn lookup_union(&self, types: &[Type]) -> Result<Type> {
        if crate::types::has_duplicates(types) {
            // It's super(all) in a definition whatever its members are.
            if types.contains(&Type::ANY) {
                return Ok(self.sctx.super_all());
            }
            return Err(Error::msg("union has a member twice"));
        }
        self.sctx
            .lookup_type_union(types)
            .ok_or_else(|| Error::msg("union member is a union"))
    }

    pub(crate) fn ref_type(&mut self, table: [u8; 16], key: usize) -> usize {
        if let Some(t) = self.finished(key) {
            let t = self.sctx.lookup_type_ref(&table, t);
            return self.typ(t);
        }
        self.push(Node::Ref(table, key))
    }

    /// Adds a named type, whose definition is given later.
    pub(crate) fn declare(&mut self, def: Def) -> usize {
        self.defs.push(def);
        self.inner.push(None);
        self.types.push(None);
        self.defs.len() - 1
    }

    /// Adds a reference to the named type `def`.
    pub(crate) fn named(&mut self, def: usize) -> usize {
        match &self.types[def] {
            Some(t) => {
                let t = t.clone();
                self.typ(t)
            }
            None => self.push(Node::Named(def)),
        }
    }

    /// Gives the definition of the named type `def`, which finishes it if
    /// it refers to no unfinished type.
    pub(crate) fn define(&mut self, def: usize, inner: usize) -> Result<()> {
        self.inner[def] = Some(inner);
        if let Some(t) = self.finished(inner).cloned() {
            self.types[def] = Some(self.finish_one(def, &t)?);
        }
        Ok(())
    }

    /// Finishes the named types, each of which must have its definition.
    pub(crate) fn finish(&mut self) -> Result<()> {
        self.check_bound()?;
        self.resolve_options()?;
        for c in self.components() {
            let d = c[0];
            let mut refs = Vec::new();
            self.refs(self.inner[d].expect("definition"), &mut refs);
            if c.len() == 1 && !refs.contains(&d) {
                let t = self.build(self.inner[d].expect("definition"), &mut HashMap::new())?;
                self.types[d] = Some(self.finish_one(d, &t)?);
            } else {
                self.finish_cycle(&c)?;
            }
        }
        Ok(())
    }

    /// Fails if a type in a scope is only names and refs that lead back to it.
    /// Code that looks for the type under it would never finish.  (Such a
    /// global type can be defined, so a table may have one.)
    fn check_bound(&self) -> Result<()> {
        let mut seen = HashSet::new();
        for d in 0..self.defs.len() {
            let mut path = Vec::new();
            let mut next = Some(d);
            while let Some(d) = next.filter(|&d| self.types[d].is_none()) {
                if !seen.insert(d) {
                    let start = path.iter().position(|&p| p == d).unwrap_or(path.len());
                    let scoped = |&&d: &&usize| !self.defs[d].scope.is_empty();
                    if let Some(&d) = path[start..].iter().find(scoped) {
                        let def = &self.defs[d];
                        return Err(Error::msg(format!(
                            "named type {:?} is bound to itself",
                            family_name(&def.scope, &def.name)
                        )));
                    }
                    break;
                }
                path.push(d);
                let mut n = self.inner[d].expect("definition");
                while let Node::Ref(_, to) = self.nodes[n] {
                    n = to;
                }
                next = match self.nodes[n] {
                    Node::Named(d) => Some(d),
                    _ => None,
                };
            }
        }
        Ok(())
    }

    /// Finishes the named type `d`, whose definition `inner` is finished.
    fn finish_one(&self, d: usize, inner: &Type) -> Result<Type> {
        let def = &self.defs[d];
        let t = if def.scope.is_empty() {
            self.sctx.lookup_type_named(&def.name, inner)?
        } else {
            self.sctx.lookup_type_scoped(&def.scope, &def.name, inner)?
        };
        self.found(d, &t)?;
        Ok(t)
    }

    /// Checks `t`, the type found for `d`, against what `d`'s source says
    /// about it, and gives it `d`'s labels.
    fn found(&self, d: usize, t: &Type) -> Result<()> {
        let def = &self.defs[d];
        let Type::Named(named) = t else {
            unreachable!("not a named type")
        };
        if let Some(claim) = &def.claim {
            let identity = hex(&self.sctx.identity_of(named)?);
            let claim = match claim {
                Claim::Identity(i) => hex(i),
                Claim::Prefix(p) => p.clone(),
            };
            if !identity.starts_with(&claim) {
                return Err(Error::msg(format!(
                    "the definition of type {} has hash {}, not {claim}",
                    family_name(&def.scope, &def.name),
                    &identity[..claim.len()],
                )));
            }
        }
        self.sctx.add_labels(named, &def.labels);
        Ok(())
    }

    /// Appends the unfinished types that `node` refers to.
    fn refs(&self, node: usize, out: &mut Vec<usize>) {
        let mut seen = HashSet::new();
        let mut todo = vec![node];
        while let Some(n) = todo.pop() {
            if !seen.insert(n) {
                continue;
            }
            match &self.nodes[n] {
                Node::Type(_) => {}
                Node::Record(fields) => todo.extend(fields.iter().map(|f| f.1)),
                Node::Wrapped(_, n) | Node::Ref(_, n) => todo.push(*n),
                Node::Optional(_) => unreachable!("optional field"),
                Node::Map(k, v) => todo.extend([k, v]),
                Node::Union(members) => todo.extend(members),
                Node::Named(d) if self.types[*d].is_none() => out.push(*d),
                Node::Named(_) => {}
            }
        }
    }

    /// The strongly connected components of the unfinished types, each
    /// after those it refers to.
    fn components(&self) -> Vec<Vec<usize>> {
        let edges: Vec<Vec<usize>> = (0..self.defs.len())
            .map(|d| {
                let mut out = Vec::new();
                if self.types[d].is_none() {
                    self.refs(self.inner[d].expect("definition"), &mut out);
                }
                out
            })
            .collect();
        let roots = (0..self.defs.len()).filter(|&d| self.types[d].is_none());
        components(roots, |d| edges[d].clone())
    }

    /// The type that `node` is, after [`Graph::finish`].
    pub(crate) fn resolve(&self, node: usize) -> Result<Type> {
        self.build(node, &mut HashMap::new())
    }

    pub(crate) fn has_definition(&self, def: usize) -> bool {
        self.inner[def].is_some()
    }

    /// Makes the type that `node` is, all of whose named types are finished
    /// or declared in the context.
    fn build(&self, node: usize, built: &mut HashMap<usize, Type>) -> Result<Type> {
        crate::stack::grow(|| {
            if let Some(t) = self.finished(node) {
                return Ok(t.clone());
            }
            if let Some(t) = built.get(&node) {
                return Ok(t.clone());
            }
            let t = match &self.nodes[node] {
                Node::Type(_) | Node::Named(_) | Node::Optional(_) => {
                    unreachable!("unfinished type")
                }
                Node::Record(fields) => {
                    let mut out = Vec::with_capacity(fields.len());
                    for (name, n) in fields {
                        out.push(Field::new(name.clone(), self.build(*n, built)?));
                    }
                    self.sctx.lookup_type_record(out)?
                }
                Node::Wrapped(code, n) => {
                    let t = self.build(*n, built)?;
                    self.wrap(*code, &t)?
                }
                Node::Map(k, v) => {
                    let k = self.build(*k, built)?;
                    let v = self.build(*v, built)?;
                    self.sctx.lookup_type_map(&k, &v)
                }
                Node::Union(members) => {
                    let mut out = Vec::with_capacity(members.len());
                    for n in members {
                        out.push(self.build(*n, built)?);
                    }
                    self.lookup_union(&out)?
                }
                Node::Ref(table, n) => {
                    let t = self.build(*n, built)?;
                    self.sctx.lookup_type_ref(table, &t)
                }
            };
            built.insert(node, t.clone());
            Ok(t)
        })
    }

    /// Finishes the types `c` of a cycle.
    fn finish_cycle(&mut self, c: &[usize]) -> Result<()> {
        // No other thread may define the types meanwhile.
        let sctx = self.sctx.clone();
        let _binder = sctx.binder_scope();
        if self.known(c)? {
            return Ok(());
        }
        let members: Vec<Member> = c.iter().map(|&d| Member::Def(d)).collect();
        if let Some(same) = self.fold(&members)? {
            for (&d, named) in c.iter().zip(same) {
                self.finish_def(d, named)?;
            }
            return Ok(());
        }
        let (cycle, _) = Cycle::new(&sctx, Some(self), &members)?;
        // The types of a cycle contain each other, so either all of them
        // are in the context or none is.
        let mut found = Vec::new();
        for (d, identity) in cycle.reps(c) {
            let def = &self.defs[d];
            if !def.scope.is_empty() {
                found.extend(sctx.scoped_with(&def.scope, &def.name, &identity));
            } else if let Some(Type::Named(named)) = sctx.lookup_by_name(&def.name) {
                named.wait()?;
                if sctx.identity_of(&named)? != identity {
                    return Err(Error::Redefined(def.name.clone()));
                }
                found.push(named);
            }
        }
        let reps = cycle.reps(c);
        if !found.is_empty() {
            if found.len() != reps.len() {
                return Err(Error::msg("types of a cycle have the hashes of others"));
            }
            for &d in c {
                self.finish_def(d, found[cycle.ranks[&Key::Def(d)]].clone())?;
            }
            return Ok(());
        }
        let mark = sctx.declared_mark();
        let mut patches = Vec::with_capacity(reps.len());
        for (d, identity) in &reps {
            let def = &self.defs[*d];
            let (named, patch) = if def.scope.is_empty() {
                let (named, patch) = sctx.declare_type_named(&def.name)?;
                named.set_identity(*identity);
                (named, patch.expect("new name"))
            } else {
                sctx.declare_scoped(&def.scope, &def.name, *identity)?
            };
            patches.push((named, patch));
        }
        let named: Vec<Arc<NamedType>> = patches.iter().map(|p| p.0.clone()).collect();
        for &d in c {
            let named = &named[cycle.ranks[&Key::Def(d)]];
            self.types[d] = Some(Type::Named(named.clone()));
        }
        let mut built = HashMap::new();
        for ((d, _), (_, patch)) in reps.iter().zip(patches) {
            let bound = self
                .build(self.inner[*d].expect("definition"), &mut built)
                .and_then(|t| sctx.bind_type_named(patch, &t));
            if let Err(e) = bound {
                c.iter().for_each(|&d| self.types[d] = None);
                sctx.retract_from(mark);
                return Err(e);
            }
        }
        let types: Arc<[Arc<NamedType>]> = named.iter().cloned().collect();
        named.iter().for_each(|n| n.set_cycle(types.clone()));
        for &d in c {
            self.found(d, self.types[d].as_ref().expect("type"))?;
        }
        Ok(())
    }

    /// Finishes the types `c` of a cycle without hashing them if the
    /// context has types with the identities their source gives and the
    /// same definitions.
    fn known(&mut self, c: &[usize]) -> Result<bool> {
        let mut found = Vec::with_capacity(c.len());
        for &d in c {
            let def = &self.defs[d];
            let named = if def.scope.is_empty() {
                match self.sctx.lookup_by_name(&def.name) {
                    Some(Type::Named(n)) => Some(n),
                    _ => None,
                }
            } else if let Some(Claim::Identity(identity)) = &def.claim {
                self.sctx.scoped_with(&def.scope, &def.name, identity)
            } else {
                None
            };
            match named.filter(|n| n.try_inner().is_some()) {
                Some(n) => found.push(n),
                None => return Ok(false),
            }
        }
        // They're the same if they are when they're assumed to be.
        for (&d, n) in c.iter().zip(&found) {
            self.types[d] = Some(Type::Named(n.clone()));
        }
        let mut built = HashMap::new();
        let same = c.iter().zip(&found).all(|(&d, n)| {
            self.build(self.inner[d].expect("definition"), &mut built)
                .is_ok_and(|t| self.sctx.any_to_super(&t) == *n.inner())
        });
        for (&d, named) in c.iter().zip(found) {
            self.types[d] = None;
            if same {
                self.finish_def(d, named)?;
            }
        }
        Ok(same)
    }

    fn finish_def(&mut self, d: usize, named: Arc<NamedType>) -> Result<()> {
        let t = Type::Named(named);
        self.found(d, &t)?;
        self.types[d] = Some(t);
        Ok(())
    }

    /// If the cycle `c` is a cycle it refers to, written out again, returns
    /// the type of that cycle that each of its types is.
    fn fold(&self, c: &[Member]) -> Result<Option<Vec<Arc<NamedType>>>> {
        let mut below = Vec::new();
        let mut seen = HashSet::new();
        for m in c {
            let Member::Def(d) = m else { unreachable!() };
            self.finished_refs(
                self.inner[*d].expect("definition"),
                &mut seen,
                &mut HashSet::new(),
                &mut below,
            );
        }
        let mut tried = HashSet::new();
        for named in below {
            self.sctx.identity_of(&named)?;
            let cycle = named.cycle();
            if cycle.is_empty() || !tried.insert(cycle[0].id()) {
                continue;
            }
            let names: HashSet<(&str, &str)> =
                cycle.iter().map(|n| (n.scope(), n.name())).collect();
            if !c.iter().all(|m| names.contains(&self.name_of(m))) {
                continue;
            }
            let mut all = c.to_vec();
            all.extend(cycle.iter().cloned().map(Member::Named));
            // If c is the cycle, there are no more ranks than the cycle has.
            let Some(ranks) = rank(&self.sctx, Some(self), &all)? else {
                continue;
            };
            let by_rank: HashMap<usize, &Arc<NamedType>> = cycle
                .iter()
                .map(|n| (ranks[&Key::Named(n.id())], n))
                .collect();
            let same: Option<Vec<_>> = c
                .iter()
                .map(|m| by_rank.get(&ranks[&m.key()]).map(|n| (*n).clone()))
                .collect();
            if same.is_some() {
                return Ok(same);
            }
        }
        Ok(None)
    }

    /// Appends the finished named types that `node` refers to directly.
    fn finished_refs(
        &self,
        node: usize,
        seen: &mut HashSet<usize>,
        types: &mut HashSet<u32>,
        out: &mut Vec<Arc<NamedType>>,
    ) {
        let mut todo = vec![node];
        while let Some(n) = todo.pop() {
            if !seen.insert(n) {
                continue;
            }
            match &self.nodes[n] {
                Node::Type(t) => named_refs(t, types, out),
                Node::Record(fields) => todo.extend(fields.iter().map(|f| f.1)),
                Node::Wrapped(_, n) | Node::Ref(_, n) => todo.push(*n),
                Node::Optional(_) => unreachable!("optional field"),
                Node::Map(k, v) => todo.extend([k, v]),
                Node::Union(members) => todo.extend(members),
                Node::Named(d) => {
                    if let Some(Type::Named(n)) = &self.types[*d] {
                        out.push(n.clone());
                    }
                }
            }
        }
    }

    fn name_of<'a>(&'a self, m: &'a Member) -> (&'a str, &'a str) {
        match m {
            Member::Def(d) => (&self.defs[*d].scope, &self.defs[*d].name),
            Member::Named(n) => (n.scope(), n.name()),
        }
    }
}

/// The ranks and identities of the types of a cycle.
struct Cycle {
    ranks: Ranks,
    /// The identity of the type with each rank.
    identities: Vec<Identity>,
}

impl Cycle {
    /// Returns the cycle of `members` and the bytes that are hashed for it.
    fn new(sctx: &Context, graph: Option<&Graph>, members: &[Member]) -> Result<(Cycle, Vec<u8>)> {
        let Some(ranks) = rank(sctx, graph, members)? else {
            return Err(Error::msg(format!(
                "a cycle of named types has more than {MAX_EXTRA_VERSIONS} versions of its types"
            )));
        };
        let by_rank: BTreeMap<usize, &Member> =
            members.iter().map(|m| (ranks[&m.key()], m)).collect();
        let mut b = Vec::new();
        put_uvarint(&mut b, by_rank.len() as u64);
        for m in by_rank.values() {
            let (scope, name) = member_name(graph, m);
            put_name(&mut b, scope);
            put_name(&mut b, name);
            encode_member(sctx, graph, &ranks, m, &mut b)?;
        }
        let digest = blake3::derive_key(CYCLE_CONTEXT, &b);
        let identities = by_rank
            .iter()
            .map(|(rank, m)| {
                let (scope, name) = member_name(graph, m);
                let mut b = vec![1];
                put_name(&mut b, scope);
                put_name(&mut b, name);
                b.extend(digest);
                put_uvarint(&mut b, *rank as u64);
                hash(&b)
            })
            .collect();
        Ok((Cycle { ranks, identities }, b))
    }

    /// One of `c` for each rank, in order, and its identity.
    fn reps(&self, c: &[usize]) -> Vec<(usize, Identity)> {
        let by_rank: BTreeMap<usize, usize> = c
            .iter()
            .rev()
            .map(|&d| (self.ranks[&Key::Def(d)], d))
            .collect();
        by_rank
            .into_iter()
            .map(|(rank, d)| (d, self.identities[rank]))
            .collect()
    }
}

/// The identity of a named type that isn't in a cycle.
pub(crate) fn identity(sctx: &Context, scope: &str, name: &str, inner: &Type) -> Result<Identity> {
    Ok(hash(&canonical(sctx, scope, name, inner)?))
}

/// The bytes that are hashed for a named type that isn't in a cycle.
fn canonical(sctx: &Context, scope: &str, name: &str, inner: &Type) -> Result<Vec<u8>> {
    let mut b = vec![0];
    put_name(&mut b, scope);
    put_name(&mut b, name);
    encode_type(sctx, &Ranks::new(), inner, &mut b)?;
    Ok(b)
}

/// Computes the identity of the global type `named`, and those of the
/// global types it contains that don't have one yet.
pub(crate) fn identify(sctx: &Context, named: &Arc<NamedType>) -> Result<()> {
    let mut nodes = vec![named.clone()];
    let mut index = HashMap::from([(named.id(), 0)]);
    let mut err = None;
    let mut looped = HashSet::new();
    let cycles = components(std::iter::once(0), |v| {
        let mut refs = Vec::new();
        match bound(&nodes[v]) {
            Ok(t) => named_refs(t, &mut HashSet::new(), &mut refs),
            Err(e) => err = Some(e),
        }
        refs.retain(|n| n.identity().is_none());
        refs.into_iter()
            .map(|n| {
                let w = *index.entry(n.id()).or_insert_with(|| {
                    nodes.push(n);
                    nodes.len() - 1
                });
                if w == v {
                    looped.insert(v);
                }
                w
            })
            .collect()
    });
    if let Some(e) = err {
        return Err(e);
    }
    for c in cycles {
        if c.len() == 1 && !looped.contains(&c[0]) {
            let n = &nodes[c[0]];
            n.set_identity(identity(sctx, n.scope(), n.name(), bound(n)?)?);
            continue;
        }
        let types: Arc<[Arc<NamedType>]> = c.iter().map(|&v| nodes[v].clone()).collect();
        let members: Vec<Member> = types.iter().cloned().map(Member::Named).collect();
        let (cycle, _) = Cycle::new(sctx, None, &members)?;
        for n in types.iter() {
            n.set_identity(cycle.identities[cycle.ranks[&Key::Named(n.id())]]);
            n.set_cycle(types.clone());
        }
    }
    Ok(())
}

fn hash(canonical: &[u8]) -> Identity {
    let mut identity = [0; 16];
    identity.copy_from_slice(&blake3::derive_key(IDENTITY_CONTEXT, canonical)[..16]);
    identity
}

fn member_name<'a>(graph: Option<&'a Graph>, m: &'a Member) -> (&'a str, &'a str) {
    match (graph, m) {
        (_, Member::Named(n)) => (n.scope(), n.name()),
        (Some(g), m) => g.name_of(m),
        (None, Member::Def(_)) => unreachable!("no graph"),
    }
}

/// Orders the types `members`, in which a reference to one of them is
/// written as its rank, so types with the same rank are the same type.
/// It returns `None` if there are too many of them for a cycle.
fn rank(sctx: &Context, graph: Option<&Graph>, members: &[Member]) -> Result<Option<Ranks>> {
    fn number<K: Ord>(keys: BTreeMap<K, Vec<Key>>) -> (Ranks, usize) {
        let n = keys.len();
        let ranks = keys
            .into_values()
            .enumerate()
            .flat_map(|(rank, ms)| ms.into_iter().map(move |m| (m, rank)))
            .collect();
        (ranks, n)
    }
    let mut keys: BTreeMap<_, Vec<Key>> = BTreeMap::new();
    for m in members {
        keys.entry(member_name(graph, m)).or_default().push(m.key());
    }
    let (mut ranks, names) = number(keys);
    let mut n = names;
    // Types that all differ stay in order, so more rounds change nothing.
    while n < members.len() {
        let mut size = 0;
        let mut keys: BTreeMap<_, Vec<Key>> = BTreeMap::new();
        for m in members {
            let mut b = Vec::new();
            encode_member(sctx, graph, &ranks, m, &mut b)?;
            size += b.len();
            check_size(size)?;
            keys.entry((ranks[&m.key()], b)).or_default().push(m.key());
        }
        let (next, found) = number(keys);
        if found == n {
            break;
        }
        if found > names + MAX_EXTRA_VERSIONS {
            return Ok(None);
        }
        (ranks, n) = (next, found);
    }
    Ok(Some(ranks))
}

fn encode_member(
    sctx: &Context,
    graph: Option<&Graph>,
    ranks: &Ranks,
    m: &Member,
    b: &mut Vec<u8>,
) -> Result<()> {
    match m {
        Member::Def(d) => {
            let g = graph.expect("graph");
            encode_node(sctx, g, ranks, g.inner[*d].expect("definition"), b)
        }
        Member::Named(n) => encode_type(sctx, ranks, bound(n)?, b),
    }
}

/// The definition of `n`, which may be one the thread is still declaring.
fn bound(n: &NamedType) -> Result<&Type> {
    n.try_inner().ok_or_else(|| {
        Error::msg(format!(
            "type {n} is used in the definition of a scoped type before it's defined"
        ))
    })
}

fn check_size(n: usize) -> Result<()> {
    if n > MAX_DEFINITION {
        return Err(Error::msg("definition of a named type is too large"));
    }
    Ok(())
}

/// The encoding of `super(all)`, which `any` is in a definition.
const SUPER_ALL: [u8; 2] = [TV_SUPER, Primitive::All as u8];

/// Appends a super type whose inner type was encoded after `at`.
fn encode_super(at: usize, b: &mut Vec<u8>) {
    // The inner type is all or was any.
    if b[at..] != SUPER_ALL {
        b.insert(at, TV_SUPER);
    }
}

/// Appends members encoded on their own as a union does: in order of their
/// bytes.
fn encode_union(mut members: Vec<Vec<u8>>, b: &mut Vec<u8>) -> Result<()> {
    members.sort_unstable();
    b.push(TV_UNION);
    put_uvarint(b, members.len() as u64);
    members.iter().for_each(|m| b.extend(m));
    check_size(b.len())
}

fn encode_node(
    sctx: &Context,
    g: &Graph,
    ranks: &Ranks,
    node: usize,
    b: &mut Vec<u8>,
) -> Result<()> {
    check_size(b.len())?;
    crate::stack::grow(|| {
        match &g.nodes[node] {
            Node::Type(t) => encode_type(sctx, ranks, t, b)?,
            Node::Optional(_) => unreachable!("optional field"),
            Node::Record(fields) => {
                b.push(TV_RECORD);
                put_uvarint(b, fields.len() as u64);
                for (name, n) in fields {
                    put_name(b, name);
                    encode_node(sctx, g, ranks, *n, b)?;
                }
            }
            Node::Wrapped(TV_SUPER, n) => {
                let at = b.len();
                encode_node(sctx, g, ranks, *n, b)?;
                encode_super(at, b);
            }
            Node::Wrapped(code, n) => {
                b.push(*code);
                encode_node(sctx, g, ranks, *n, b)?;
            }
            Node::Map(k, v) => {
                b.push(TV_MAP);
                encode_node(sctx, g, ranks, *k, b)?;
                encode_node(sctx, g, ranks, *v, b)?;
            }
            Node::Union(members) if members.iter().any(|&n| g.finished(n) == Some(&Type::ANY)) => {
                b.extend(SUPER_ALL)
            }
            Node::Union(members) => {
                let mut out = Vec::with_capacity(members.len());
                for n in members {
                    let mut m = Vec::new();
                    encode_node(sctx, g, ranks, *n, &mut m)?;
                    out.push(m);
                }
                encode_union(out, b)?;
            }
            Node::Ref(table, n) => {
                b.push(TV_REF);
                b.extend(table);
                encode_node(sctx, g, ranks, *n, b)?;
            }
            Node::Named(d) => match (&g.types[*d], ranks.get(&Key::Def(*d))) {
                (_, Some(rank)) => {
                    b.push(CYCLE_MEMBER);
                    put_uvarint(b, *rank as u64);
                }
                (Some(t), None) => encode_type(sctx, ranks, t, b)?,
                (None, None) => unreachable!("unfinished type outside its cycle"),
            },
        }
        Ok(())
    })
}

fn encode_type(sctx: &Context, ranks: &Ranks, t: &Type, b: &mut Vec<u8>) -> Result<()> {
    check_size(b.len())?;
    crate::stack::grow(|| {
        match t {
            Type::Primitive(Primitive::Any) => b.extend(SUPER_ALL),
            Type::Primitive(p) => b.push(p.id() as u8),
            Type::Record(fields) => {
                b.push(TV_RECORD);
                put_uvarint(b, fields.len() as u64);
                for f in fields.iter() {
                    put_name(b, &f.name);
                    encode_type(sctx, ranks, &f.ty, b)?;
                }
            }
            Type::Array(t) => {
                b.push(TV_ARRAY);
                encode_type(sctx, ranks, t, b)?;
            }
            Type::Set(t) => {
                b.push(TV_SET);
                encode_type(sctx, ranks, t, b)?;
            }
            Type::Error(t) => {
                b.push(TV_ERROR);
                encode_type(sctx, ranks, t, b)?;
            }
            Type::Super(t) => {
                let at = b.len();
                encode_type(sctx, ranks, t, b)?;
                encode_super(at, b);
            }
            Type::Option(t) => {
                b.push(TV_OPTION);
                encode_type(sctx, ranks, t, b)?;
            }
            Type::Map(kv) => {
                b.push(TV_MAP);
                encode_type(sctx, ranks, &kv.0, b)?;
                encode_type(sctx, ranks, &kv.1, b)?;
            }
            Type::Union(members) if members.contains(&Type::ANY) => b.extend(SUPER_ALL),
            Type::Union(members) => {
                let mut out = Vec::with_capacity(members.len());
                for t in members.iter() {
                    let mut m = Vec::new();
                    encode_type(sctx, ranks, t, &mut m)?;
                    out.push(m);
                }
                encode_union(out, b)?;
            }
            Type::Enum(symbols) => {
                b.push(TV_ENUM);
                put_uvarint(b, symbols.len() as u64);
                symbols.iter().for_each(|s| put_name(b, s));
            }
            Type::Decimal(d) => {
                b.push(TV_DECIMAL);
                put_uvarint(b, u64::from(d.0));
                put_uvarint(b, u64::from(d.1));
            }
            Type::Ref(r) => {
                b.push(TV_REF);
                b.extend(r.0);
                encode_type(sctx, ranks, &r.1, b)?;
            }
            Type::Named(n) => match ranks.get(&Key::Named(n.id())) {
                Some(rank) => {
                    b.push(CYCLE_MEMBER);
                    put_uvarint(b, *rank as u64);
                }
                None => {
                    let identity = sctx.identity_of(n)?;
                    b.push(PINNED);
                    put_name(b, n.scope());
                    put_name(b, n.name());
                    b.extend(identity);
                }
            },
        }
        Ok(())
    })
}

/// Appends the named types `t` refers to directly, but for those in `seen`,
/// which has the type IDs of the types looked at.
pub(crate) fn named_refs(t: &Type, seen: &mut HashSet<u32>, out: &mut Vec<Arc<NamedType>>) {
    let mut todo = vec![t];
    while let Some(t) = todo.pop() {
        if matches!(t, Type::Primitive(_)) || !seen.insert(t.type_id()) {
            continue;
        }
        match t {
            Type::Primitive(_) | Type::Enum(_) | Type::Decimal(_) => {}
            Type::Record(fields) => todo.extend(fields.iter().map(|f| &f.ty)),
            Type::Array(t) | Type::Set(t) | Type::Error(t) | Type::Super(t) | Type::Option(t) => {
                todo.push(t)
            }
            Type::Map(kv) => todo.extend([&kv.0, &kv.1]),
            Type::Union(members) => todo.extend(members.iter()),
            Type::Ref(r) => todo.push(&r.1),
            Type::Named(n) => out.push(n.clone()),
        }
    }
}

/// Tarjan's strongly connected components of the nodes that `roots` reach
/// by `edges`, each after those it refers to.
fn components(
    roots: impl Iterator<Item = usize>,
    mut edges: impl FnMut(usize) -> Vec<usize>,
) -> Vec<Vec<usize>> {
    const NEW: usize = usize::MAX;
    let (mut index, mut low, mut on) = (Vec::new(), Vec::new(), Vec::new());
    let (mut stack, mut out, mut next) = (Vec::new(), Vec::new(), 0);
    // Each node being visited, its edges, and how many of them were taken.
    let mut visiting: Vec<(usize, Vec<usize>, usize)> = Vec::new();
    for root in roots {
        let mut enter = (index.get(root).copied().unwrap_or(NEW) == NEW).then_some(root);
        loop {
            if let Some(v) = enter.take() {
                if index.len() <= v {
                    index.resize(v + 1, NEW);
                    low.resize(v + 1, NEW);
                    on.resize(v + 1, false);
                }
                (index[v], low[v], on[v]) = (next, next, true);
                next += 1;
                stack.push(v);
                visiting.push((v, edges(v), 0));
            }
            let Some((v, es, taken)) = visiting.last_mut() else {
                break;
            };
            let v = *v;
            if let Some(&w) = es.get(*taken) {
                *taken += 1;
                if index.get(w).copied().unwrap_or(NEW) == NEW {
                    enter = Some(w);
                } else if on[w] {
                    low[v] = low[v].min(index[w]);
                }
                continue;
            }
            visiting.pop();
            if let Some((parent, ..)) = visiting.last() {
                low[*parent] = low[*parent].min(low[v]);
            }
            if low[v] == index[v] {
                let mut c = Vec::new();
                while let Some(w) = stack.pop() {
                    on[w] = false;
                    c.push(w);
                    if w == v {
                        break;
                    }
                }
                c.reverse();
                out.push(c);
            }
        }
    }
    out
}

/// The start of `identity` in hex, of at least 6 digits, that no other of
/// `all` starts with.
pub(crate) fn hash_prefix<'a>(
    identity: &Identity,
    all: impl IntoIterator<Item = &'a Identity>,
) -> String {
    let hash = hex(identity);
    let mut n = 6;
    for other in all.into_iter().filter(|&other| other != identity) {
        let other = hex(other);
        let same = hash.bytes().zip(other.bytes()).take_while(|(a, b)| a == b);
        n = n.max(same.count() + 1);
    }
    hash[..n].to_string()
}

impl Context {
    /// Returns types of the context in `scope`, which isn't empty, with the
    /// names and definitions of `types`, which are named types that may refer
    /// to each other.  Where one of `types` refers to another, its counterpart
    /// refers to the other's.
    pub fn lookup_types_in_scope(&self, scope: &str, types: &[Type]) -> Result<Vec<Type>> {
        let mut graph = Graph::new(self, true);
        let mut defs = HashMap::new();
        for t in types {
            let Type::Named(named) = t else {
                return Err(Error::msg(format!("type {t} isn't a named type")));
            };
            let def = graph.declare(Def {
                scope: scope.into(),
                name: named.name().to_string(),
                labels: Vec::new(),
                claim: None,
            });
            defs.insert(named.id(), (def, named));
        }
        // In the order of `types` so that the context is deterministic.
        for t in types {
            let (def, named) = defs[&t.type_id()];
            let inner = graph.copy(named.inner(), &defs)?;
            graph.define(def, inner)?;
        }
        graph.finish()?;
        types
            .iter()
            .map(|t| {
                let node = graph.named(defs[&t.type_id()].0);
                graph.resolve(node)
            })
            .collect()
    }
}

impl Graph {
    /// Adds a copy of `t`, a type of another context, in which the named types
    /// in `defs`, by ID, are replaced by types of the graph.
    fn copy(&mut self, t: &Type, defs: &HashMap<u32, (usize, &Arc<NamedType>)>) -> Result<usize> {
        crate::stack::grow(|| match t {
            Type::Named(n) if defs.contains_key(&n.id()) => Ok(self.named(defs[&n.id()].0)),
            Type::Primitive(_) | Type::Enum(_) | Type::Decimal(_) | Type::Named(_) => {
                let t = self.sctx.translate_type(t)?;
                Ok(self.typ(t))
            }
            Type::Record(fields) => {
                let fields = fields
                    .iter()
                    .map(|f| Ok((f.name.clone(), self.copy(&f.ty, defs)?)))
                    .collect::<Result<_>>()?;
                self.record(fields)
            }
            Type::Array(t) => self.copy_wrapped(TV_ARRAY, t, defs),
            Type::Set(t) => self.copy_wrapped(TV_SET, t, defs),
            Type::Error(t) => self.copy_wrapped(TV_ERROR, t, defs),
            Type::Super(t) => self.copy_wrapped(TV_SUPER, t, defs),
            Type::Option(t) => self.copy_wrapped(TV_OPTION, t, defs),
            Type::Map(kv) => {
                let key = self.copy(&kv.0, defs)?;
                let val = self.copy(&kv.1, defs)?;
                Ok(self.map(key, val))
            }
            Type::Union(types) => {
                let members = types
                    .iter()
                    .map(|t| self.copy(t, defs))
                    .collect::<Result<_>>()?;
                self.union(members)
            }
            Type::Ref(r) => {
                let key = self.copy(&r.1, defs)?;
                Ok(self.ref_type(r.0, key))
            }
        })
    }

    fn copy_wrapped(
        &mut self,
        code: u8,
        t: &Type,
        defs: &HashMap<u32, (usize, &Arc<NamedType>)>,
    ) -> Result<usize> {
        let node = self.copy(t, defs)?;
        self.wrapped(code, node)
    }
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// A family's scope and name for an error, e.g., `acme.com/billing.User`,
/// or just the name of a global type.
pub(crate) fn family_name(scope: &str, name: &str) -> String {
    let mut s = String::new();
    if !scope.is_empty() {
        s = format!("{scope}.");
    }
    crate::types::format_type_name(&mut s, name);
    s
}

#[cfg(test)]
mod tests;
