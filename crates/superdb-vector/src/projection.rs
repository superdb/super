//! Projections: the trees of record fields to load from storage.
//!
//! Go source: `pkg/field/projection.go`, `pkg/field/projection_test.go`.
//! Go's `Projection` is a slice whose nil value means all of the data; here
//! that's [`Projection::all`], an inner `None`, and Go's `len(p)` is
//! [`Projection::len`], which is 0 for both.

use crate::types::{Type, TypeView, view};

/// A path of field names (Go's `field.Path`).  An empty path is `this`.
pub type Path = Vec<String>;

/// Go's `field.Dotted`: the path of the dotted field names in `s`.
pub fn dotted(s: &str) -> Path {
    s.split('.').map(str::to_string).collect()
}

/// A tree of the record fields to be loaded from storage (Go's
/// `field.Projection`).  [`Projection::all`] means all of the data and an
/// empty projection ([`Projection::none`]) means none of it.  The children
/// of a [`ProjectionNode`] are the fields needed from the value at that
/// node, and [`Projection::all`] means all of that value.
///
/// A projection may also contain a type node (a node with `types` set),
/// which means the type of the value at that point is needed but its data
/// only for the fields of the other nodes.  The types of all the other
/// fields are needed but not their data.  A projection of just a type node
/// thus means only the type of the value is needed.
///
/// A projection may instead consist of assertion nodes (nodes with `assert`
/// set), which mean the value is used only through type assertions (e.g.,
/// `this.(T)`).  The type of the value is needed and, where it has the type
/// of an assertion node (as a type assertion would match it), its data is
/// projected with the node's projection, but where it has none of the
/// types, only its type is needed.
///
/// A projection may be guarded (see [`Guard`], which Go doesn't have): it
/// needs all of a value that isn't a record, or all of a record that may
/// have certain paths, and otherwise the guard's inner projection.  A
/// guarded projection has no nodes and is [`Projection::is_all`], so a
/// reader that doesn't resolve guards (see [`Projection::resolve_guard`])
/// loads all of the value, which is slower but correct.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Projection(Option<Vec<ProjectionNode>>, Option<Box<Guard>>);

/// The guard of a guarded [`Projection`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Guard {
    /// All of a value that isn't a record is needed.
    pub non_record: bool,
    /// All of a record that may have any of these paths is needed.
    pub has: Vec<Path>,
    /// The projection otherwise.
    pub inner: Projection,
}

/// How much of a value's type a type node of a [`Projection`] needs.  Each
/// need includes the ones before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TypeNeed {
    /// The type of the value itself, as typeof gives it, but not the types
    /// of the values in its unions and options.
    Shallow,
    /// The types of the values in the value too, which under and a type
    /// assertion reveal, and what's needed to defuse it: the tags of its
    /// unions and options and the data of its super values and of its
    /// containers of them.
    Tags,
    /// Also the data of its maps, whose keys a path through the value may
    /// name.
    Deep,
    /// What downcasting the values of a super value to their subtypes
    /// needs.  Unlike for the others, the data of arrays and sets is needed
    /// since the types of their elements may change, even if there's only
    /// one: an empty array may be downcast to one of none.
    Downcast,
}

/// A node of a [`Projection`] (Go's `field.ProjectionNode`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectionNode {
    /// The field name.
    pub name: String,
    /// The projection of the field's value.
    pub proj: Projection,
    /// What's needed for a type node.
    pub types: Option<TypeNeed>,
    /// True for an assertion node, whose asserted type has the ID
    /// `type_id`: a DAG type ID in a DAG and a type ID of the query's
    /// context at runtime.
    pub assert: bool,
    /// See `assert`.
    pub type_id: u32,
}

impl ProjectionNode {
    /// A node for the field `name` with projection `proj`.
    pub fn field(name: impl Into<String>, proj: Projection) -> ProjectionNode {
        ProjectionNode {
            name: name.into(),
            proj,
            ..ProjectionNode::default()
        }
    }

    /// A type node.
    pub fn types(need: TypeNeed) -> ProjectionNode {
        ProjectionNode {
            types: Some(need),
            ..ProjectionNode::default()
        }
    }

    /// An assertion node of the type with ID `type_id`.
    pub fn assertion(type_id: u32, proj: Projection) -> ProjectionNode {
        ProjectionNode {
            proj,
            assert: true,
            type_id,
            ..ProjectionNode::default()
        }
    }
}

/// An assertion node of a [`Projection`] in the flat form given by
/// [`Projection::flatten_asserts`] (Go's `field.AssertPath`), e.g., for a
/// DAG.  `path` leads to the asserted value from the root or, if `parent`
/// isn't -1, from the value asserted by the `AssertPath` with index
/// `parent`.  If `has_projection` is false, all of the data of the asserted
/// value is needed, and otherwise `projection` and `type_projection` are as
/// for [`Projection::maybe`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AssertPath {
    /// The index of the parent assertion, or -1.
    pub parent: i64,
    /// The path from the parent.
    pub path: Path,
    /// The asserted type.
    pub type_id: u32,
    /// Whether the projections apply.
    pub has_projection: bool,
    /// The paths of the data needed.
    pub projection: Vec<Path>,
    /// The paths of the types needed.
    pub type_projection: Vec<Path>,
}

impl Projection {
    /// All of the data (Go's nil projection).
    pub const fn all() -> Projection {
        Projection(None, None)
    }

    /// None of the data (Go's empty, non-nil projection).
    pub fn none() -> Projection {
        Projection(Some(Vec::new()), None)
    }

    /// The projection of `nodes`.
    pub fn of(nodes: Vec<ProjectionNode>) -> Projection {
        Projection(Some(nodes), None)
    }

    /// Go's `NewProjection`: the projection of the data at `paths`.
    pub fn new(paths: &[Path]) -> Projection {
        let mut p = Projection::all();
        for path in paths {
            p = p.insert_path(path);
        }
        p
    }

    /// Go's `NewProjectionMaybe`: the projection for `paths` where only
    /// the types are needed for the values at `type_paths` and where
    /// `asserts`, which holds the paths to assertion nodes, is merged in.
    pub fn maybe(
        has_projection: bool,
        paths: &[Path],
        type_paths: &[Path],
        asserts: Projection,
    ) -> Projection {
        if !has_projection {
            return Projection::all();
        }
        if paths.is_empty() && type_paths.is_empty() && asserts.nodes().is_empty() {
            return Projection::none();
        }
        let mut p = Projection::new(paths);
        for path in type_paths {
            p = p.insert_type_path(path);
        }
        p.insert_asserts(asserts)
    }

    /// Returns true for [`Projection::all`] (Go's `p == nil`), and for a
    /// guarded projection, which may need all of the data.
    pub fn is_all(&self) -> bool {
        self.0.is_none()
    }

    /// Returns the nodes, of which [`Projection::all`] has none.
    pub fn nodes(&self) -> &[ProjectionNode] {
        self.0.as_deref().unwrap_or(&[])
    }

    /// Returns the number of nodes (Go's `len(p)`).
    pub fn len(&self) -> usize {
        self.nodes().len()
    }

    fn push(&mut self, node: ProjectionNode) {
        self.0.get_or_insert_with(Vec::new).push(node);
    }

    fn node_mut(&mut self, i: usize) -> &mut ProjectionNode {
        &mut self.0.as_mut().expect("projection node")[i]
    }

    /// Merges `q`, whose nodes lead to assertion nodes, into `self`.
    fn insert_asserts(mut self, q: Projection) -> Projection {
        for node in q.0.unwrap_or_default() {
            if node.assert {
                self.push(node);
                continue;
            }
            match self.index(&node.name) {
                None => self.push(node),
                Some(i) => {
                    // (If the node's projection is all, all of the data is
                    // already needed.)
                    if !self.nodes()[i].proj.is_all() {
                        let n = self.node_mut(i);
                        n.proj = std::mem::take(&mut n.proj).insert_asserts(node.proj);
                    }
                }
            }
        }
        self
    }

    fn insert_path(mut self, path: &[String]) -> Projection {
        let Some((first, rest)) = path.split_first() else {
            return Projection::all();
        };
        let i = match self.index(first) {
            Some(i) => i,
            None => {
                self.push(ProjectionNode::field(first.clone(), Projection::all()));
                self.len() - 1
            }
        };
        let n = self.node_mut(i);
        n.proj = std::mem::take(&mut n.proj).insert_path(rest);
        self
    }

    fn insert_type_path(mut self, path: &[String]) -> Projection {
        let Some((first, rest)) = path.split_first() else {
            if !self.has_types() {
                self.push(ProjectionNode::types(TypeNeed::Deep));
            }
            return self;
        };
        let i = match self.index(first) {
            Some(i) => {
                if self.nodes()[i].proj.is_all() {
                    // All of the data at this node is already needed.
                    return self;
                }
                i
            }
            None => {
                self.push(ProjectionNode::field(first.clone(), Projection::all()));
                self.len() - 1
            }
        };
        let n = self.node_mut(i);
        n.proj = std::mem::take(&mut n.proj).insert_type_path(rest);
        self
    }

    /// Sets what the type node at `path` needs, adding the node if there
    /// isn't one and not all of the data there is already needed.  (A type
    /// node otherwise needs `Deep`.)
    pub fn insert_type_need(self, path: &[String], need: TypeNeed) -> Projection {
        let mut p = self.insert_type_path(path);
        let mut q = &mut p;
        for name in path {
            match q.index(name) {
                Some(i) => q = &mut q.node_mut(i).proj,
                None => return p,
            }
        }
        if let Some(i) = q.nodes().iter().position(|n| n.types.is_some()) {
            q.node_mut(i).types = Some(need);
        }
        p
    }

    /// Sets what every type node needs, other than those of assertions.
    fn with_type_need(mut self, need: TypeNeed) -> Projection {
        for n in self.0.iter_mut().flatten() {
            if n.types.is_some() {
                n.types = Some(need);
            } else if !n.assert {
                n.proj = std::mem::take(&mut n.proj).with_type_need(need);
            }
        }
        self
    }

    fn index(&self, name: &str) -> Option<usize> {
        self.nodes()
            .iter()
            .position(|n| n.types.is_none() && !n.assert && n.name == name)
    }

    /// Go's `Lookup`: the projection of the node named `name`.
    pub fn lookup(&self, name: &str) -> Option<&Projection> {
        self.index(name).map(|i| &self.nodes()[i].proj)
    }

    /// Go's `HasTypes`: true if there's a type node.
    pub fn has_types(&self) -> bool {
        self.types_need().is_some()
    }

    /// What the type node, if there is one, needs.
    pub fn types_need(&self) -> Option<TypeNeed> {
        self.nodes().iter().find_map(|n| n.types)
    }

    /// Go's `HasAsserts`: true if there's an assertion node.
    pub fn has_asserts(&self) -> bool {
        self.nodes().iter().any(|n| n.assert)
    }

    /// Go's `Asserts`: the assertion nodes.
    pub fn asserts(&self) -> impl Iterator<Item = &ProjectionNode> {
        self.nodes().iter().filter(|n| n.assert)
    }

    /// Go's `TypesOnly`: true if the projection is just a type node.
    pub fn types_only(&self) -> bool {
        self.len() == 1 && self.has_types()
    }

    /// What's needed of the type of a value if the projection needs none of
    /// its data: as for the type node if that's all there is, and otherwise
    /// at least `Deep` for the paths through the value to other types.
    pub fn only_types(&self) -> Option<TypeNeed> {
        fn only(p: &Projection) -> bool {
            crate::stack::grow(|| {
                p.has_types()
                    && p.nodes()
                        .iter()
                        .all(|n| n.types.is_some() || !n.assert && only(&n.proj))
            })
        }
        let need = self.types_need()?;
        if self.len() == 1 {
            return Some(need);
        }
        only(self).then_some(need.max(TypeNeed::Deep))
    }

    /// Go's `NoTypes`: the projection with each node that needs only types
    /// (or has assertion nodes) replaced with one that needs all of the
    /// data, for readers that don't support type-only projections.
    pub fn no_types(&self) -> Projection {
        if self.has_types() || self.has_asserts() {
            return Projection::all();
        }
        if self.nodes().is_empty() {
            return self.clone();
        }
        Projection::of(
            self.nodes()
                .iter()
                .map(|n| ProjectionNode::field(n.name.clone(), n.proj.no_types()))
                .collect(),
        )
    }

    /// Go's `Contains`: true if the data of `q` is in the projection.
    pub fn contains(&self, q: &Projection) -> bool {
        if self.1.is_some() {
            // A guarded projection may load only its inner projection.
            return q.is_empty();
        }
        if self.is_all() {
            return true;
        }
        if q.is_all() {
            return false;
        }
        for qn in q.nodes() {
            if qn.assert {
                // Don't bother comparing assertion nodes.
                return false;
            }
            if qn.types.is_some() {
                if self.types_need() < qn.types {
                    return false;
                }
                continue;
            }
            // Go's map of names keeps the last node of a name.
            let p = self
                .nodes()
                .iter()
                .rev()
                .find(|n| n.types.is_none() && n.name == qn.name);
            match p {
                Some(p) if p.proj.contains(&qn.proj) => {}
                _ => return false,
            }
        }
        true
    }

    /// The guard, if the projection is guarded.
    pub fn guard(&self) -> Option<&Guard> {
        self.1.as_deref()
    }

    /// True if the projection has a guard at any depth.
    pub fn has_guards(&self) -> bool {
        self.1.is_some() || self.nodes().iter().any(|n| n.proj.has_guards())
    }

    /// Guards the value at `path` (see [`Guard`]).  If all of it is
    /// already needed, it needs no guard.  Guards must be inserted outer
    /// ones first.
    pub fn insert_guard(mut self, path: &[String], non_record: bool, has: Vec<Path>) -> Projection {
        if let Some(g) = &mut self.1 {
            if path.is_empty() {
                g.non_record |= non_record;
                g.has.extend(has);
            } else {
                g.inner = std::mem::take(&mut g.inner).insert_guard(path, non_record, has);
            }
            return self;
        }
        if self.is_all() || (!non_record && has.is_empty()) {
            return self;
        }
        let Some((first, rest)) = path.split_first() else {
            return Projection(
                None,
                Some(Box::new(Guard {
                    non_record,
                    has,
                    inner: self,
                })),
            );
        };
        let i = match self.index(first) {
            Some(i) => i,
            None => {
                self.push(ProjectionNode::field(first.clone(), Projection::none()));
                self.len() - 1
            }
        };
        let n = self.node_mut(i);
        n.proj = std::mem::take(&mut n.proj).insert_guard(rest, non_record, has);
        self
    }

    /// Resolves the guard (if any) of a projection of values of type
    /// `typ`: all of the data if the guard needs all of any value of the
    /// type, and otherwise its inner projection.  The values of a union or
    /// an option are each projected for their own type, so for one that
    /// needs no data of any member, this returns `None`: the guard is
    /// resolved for each member.  (A union that needs all of the data of a
    /// member needs all of it, as put and rename wrap the value of the
    /// union, whose type has the other members' types.)
    pub fn resolve_guard(&self, typ: &Type) -> Option<Projection> {
        let Some(g) = &self.1 else {
            return Some(self.clone());
        };
        if needs_all(g, typ) {
            return Some(Projection::all());
        }
        match view(typ.under()) {
            TypeView::Union(_) | TypeView::Option(_) => None,
            _ => Some(g.inner.clone()),
        }
    }

    /// Go's `IsEmpty`: true for [`Projection::none`].
    pub fn is_empty(&self) -> bool {
        matches!(&self.0, Some(v) if v.is_empty())
    }

    /// Go's `Paths`: the paths of the data.  A node that contains a type
    /// node is treated as needing all of its data.  The projection must not
    /// have a type node at its top level (see [`Projection::no_types`]).
    pub fn paths(&self) -> Vec<Path> {
        let mut paths = Vec::new();
        for n in self.nodes() {
            if n.types.is_some() || n.assert {
                continue;
            }
            if !n.proj.nodes().is_empty() && !n.proj.has_types() && !n.proj.has_asserts() {
                for path in n.proj.paths() {
                    let mut p = vec![n.name.clone()];
                    p.extend(path);
                    paths.push(p);
                }
            } else {
                paths.push(vec![n.name.clone()]);
            }
        }
        paths
    }

    /// Go's `HasTypesAnywhere`: true if there's a type node or an assertion
    /// node at any depth.
    pub fn has_types_anywhere(&self) -> bool {
        self.nodes()
            .iter()
            .any(|n| n.types.is_some() || n.assert || n.proj.has_types_anywhere())
    }

    /// Go's `FlattenAsserts`: the assertion nodes, which the other nodes
    /// lead to (see [`Projection::maybe`]), as [`AssertPath`]s.
    pub fn flatten_asserts(&self) -> Vec<AssertPath> {
        let mut out = Vec::new();
        flatten_asserts(self, &[], -1, &mut out);
        out
    }

    /// Go's `UnflattenAsserts`: the projection for `asserts` (see
    /// [`Projection::flatten_asserts`]).
    pub fn unflatten_asserts(asserts: &[AssertPath]) -> Projection {
        unflatten_asserts(asserts, -1)
    }

    /// Go's `split`: appends the paths of the data and of the types needed
    /// to `fields` and `type_fields` and returns the nodes that lead to
    /// assertion nodes.
    fn split(
        &self,
        path: &[String],
        fields: &mut Vec<Path>,
        type_fields: &mut Vec<Path>,
    ) -> Projection {
        let mut out = Projection::all();
        for n in self.nodes() {
            if n.types.is_some() {
                type_fields.push(path.to_vec());
            } else if n.assert {
                out.push(n.clone());
            } else {
                let mut p = path.to_vec();
                p.push(n.name.clone());
                if n.proj.is_all() {
                    fields.push(p);
                } else {
                    let sub = n.proj.split(&p, fields, type_fields);
                    if !sub.is_all() {
                        out.push(ProjectionNode::field(n.name.clone(), sub));
                    }
                }
            }
        }
        out
    }
}

/// True if `g` needs all of a value of type `typ`.
fn needs_all(g: &Guard, typ: &Type) -> bool {
    crate::stack::grow(|| match view(typ.under()) {
        TypeView::Union(types) => types.iter().any(|t| needs_all(g, t)),
        // A none is not a record.
        TypeView::Option(t) => g.non_record || needs_all(g, t),
        TypeView::Super(_) => true,
        under => {
            (g.non_record && !matches!(under, TypeView::Record(_)))
                || g.has.iter().any(|p| may_have(typ, p))
        }
    })
}

/// True if a value of type `typ` may have the field at `path`: if a
/// record on the path has the field, or a union or a super type on the
/// path may lead to one, or a map with string keys is on the path (whose
/// keys a rename renames as fields).
fn may_have(typ: &Type, path: &[String]) -> bool {
    crate::stack::grow(|| {
        let Some((first, rest)) = path.split_first() else {
            return true;
        };
        match view(typ.under()) {
            TypeView::Record(fields) => fields
                .iter()
                .find(|f| f.name == *first)
                .is_some_and(|f| may_have(&f.ty, rest)),
            TypeView::Union(types) => types.iter().any(|t| may_have(t, path)),
            TypeView::Option(t) => may_have(t, path),
            TypeView::Map(k, _) => *k.under() == Type::STRING,
            TypeView::Super(_) => true,
            _ => false,
        }
    })
}

fn flatten_asserts(p: &Projection, path: &[String], parent: i64, out: &mut Vec<AssertPath>) {
    for n in p.nodes() {
        if !n.assert {
            let mut sub = path.to_vec();
            sub.push(n.name.clone());
            flatten_asserts(&n.proj, &sub, parent, out);
            continue;
        }
        let i = out.len();
        out.push(AssertPath {
            parent,
            path: path.to_vec(),
            type_id: n.type_id,
            has_projection: !n.proj.is_all(),
            ..AssertPath::default()
        });
        if !n.proj.is_all() {
            let (mut fields, mut type_fields) = (Vec::new(), Vec::new());
            let asserts = n.proj.split(&[], &mut fields, &mut type_fields);
            out[i].projection = fields;
            out[i].type_projection = type_fields;
            flatten_asserts(&asserts, &[], i as i64, out);
        }
    }
}

fn unflatten_asserts(asserts: &[AssertPath], parent: i64) -> Projection {
    let mut p = Projection::all();
    for (i, a) in asserts.iter().enumerate() {
        if a.parent != parent {
            continue;
        }
        let proj = if a.has_projection {
            Projection::maybe(
                true,
                &a.projection,
                &a.type_projection,
                unflatten_asserts(asserts, i as i64),
            )
            // An assertion looks at the types of a value's unions and
            // options but not at the keys of its maps.
            .with_type_need(TypeNeed::Tags)
        } else {
            Projection::all()
        };
        let mut node = ProjectionNode::assertion(a.type_id, proj);
        for name in a.path.iter().rev() {
            node = ProjectionNode::field(name.clone(), Projection::of(vec![node]));
        }
        p = p.insert_asserts(Projection::of(vec![node]));
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(s: &[&str]) -> Path {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn projection() {
        let cases: Vec<Vec<Path>> = vec![
            vec![path(&["a", "b"])],
            vec![path(&["a", "b"]), path(&["c", "d"])],
            vec![path(&["a", "b"]), path(&["a", "c"])],
            vec![path(&["a", "b", "c"]), path(&["a", "b", "d"])],
        ];
        for c in cases {
            let proj = Projection::new(&c);
            assert_eq!(c, proj.paths(), "projection: {proj:?}");
        }
    }

    #[test]
    fn flatten_asserts() {
        // a.(T1)[x, b.(T2)] and c.(T3), which needs all of the data.
        let mut inner = Projection::maybe(true, &[path(&["x"])], &[path(&[])], Projection::all());
        inner.push(ProjectionNode::field(
            "b",
            Projection::of(vec![ProjectionNode::assertion(
                2,
                Projection::of(vec![ProjectionNode::types(TypeNeed::Deep)]),
            )]),
        ));
        let p = Projection::of(vec![
            ProjectionNode::field(
                "a",
                Projection::of(vec![ProjectionNode::assertion(1, inner)]),
            ),
            ProjectionNode::field(
                "c",
                Projection::of(vec![ProjectionNode::assertion(3, Projection::all())]),
            ),
        ]);
        let flat = p.flatten_asserts();
        assert_eq!(
            flat,
            vec![
                AssertPath {
                    parent: -1,
                    path: path(&["a"]),
                    type_id: 1,
                    has_projection: true,
                    projection: vec![path(&["x"])],
                    type_projection: vec![path(&[])],
                },
                AssertPath {
                    parent: 0,
                    path: path(&["b"]),
                    type_id: 2,
                    has_projection: true,
                    projection: vec![],
                    type_projection: vec![path(&[])],
                },
                AssertPath {
                    parent: -1,
                    path: path(&["c"]),
                    type_id: 3,
                    ..AssertPath::default()
                },
            ]
        );
        assert_eq!(flat, Projection::unflatten_asserts(&flat).flatten_asserts());
        assert!(p.has_types_anywhere());
        assert!(
            Projection::of(vec![ProjectionNode::assertion(1, Projection::all())])
                .no_types()
                .is_all()
        );
        assert_eq!(p.paths(), vec![path(&["a"]), path(&["c"])]);
    }

    #[test]
    fn guards() {
        use crate::types::{Context, Field};
        let sctx = Context::new();
        let rec = sctx
            .lookup_type_record(vec![
                Field::new("a", Type::INT64),
                Field::new(
                    "b",
                    sctx.lookup_type_record(vec![Field::new("c", Type::INT64)])
                        .unwrap(),
                ),
            ])
            .unwrap();
        let arr = sctx.lookup_type_array(&rec);
        let a = Projection::new(&[path(&["a"])]);
        let g = a.clone().insert_guard(&[], true, vec![path(&["b", "c"])]);
        // Code that doesn't resolve guards sees all of the data.
        assert!(g.is_all() && !g.is_empty() && g.nodes().is_empty());
        assert!(!g.contains(&a) && g.contains(&Projection::none()));
        assert!(Projection::all().contains(&g) && !a.contains(&g));
        // A record that has a guarded path needs all of it, as does a
        // value that isn't a record.
        assert_eq!(g.resolve_guard(&rec), Some(Projection::all()));
        assert_eq!(g.resolve_guard(&arr), Some(Projection::all()));
        let g = a.clone().insert_guard(&[], true, vec![path(&["b", "x"])]);
        assert_eq!(g.resolve_guard(&rec), Some(a.clone()));
        // A union is resolved for each member unless one needs all.
        let u = sctx.must_lookup_type_union(&[rec.clone(), Type::INT64]);
        assert_eq!(g.resolve_guard(&u), Some(Projection::all()));
        let no_rec = a.clone().insert_guard(&[], false, vec![path(&["x"])]);
        assert_eq!(no_rec.resolve_guard(&u), None);
        assert_eq!(no_rec.resolve_guard(&Type::INT64), Some(a.clone()));
        // A guard below the top, and one where all is already needed.
        let nested = a.clone().insert_guard(&path(&["b"]), true, Vec::new());
        assert!(nested.lookup("b").unwrap().guard().is_some());
        assert!(nested.has_guards() && !a.has_guards());
        assert_eq!(
            Projection::all().insert_guard(&[], true, Vec::new()),
            Projection::all()
        );
    }

    #[test]
    fn contains() {
        let ab = Projection::new(&[path(&["a", "b"])]);
        let a = Projection::new(&[path(&["a"])]);
        assert!(a.contains(&ab));
        assert!(!ab.contains(&a));
        assert!(Projection::all().contains(&a));
        assert!(!a.contains(&Projection::all()));
        assert!(a.contains(&Projection::none()));
    }

    #[test]
    fn shallow_types() {
        let types = |paths: &[Path]| Projection::maybe(true, &[], paths, Projection::all());
        let deep = types(&[path(&["a"]), path(&["b", "c"])]);
        let p = deep
            .clone()
            .insert_type_need(&path(&["b", "c"]), TypeNeed::Shallow);
        let need = |p: &Projection, name| p.lookup(name).unwrap().types_need();
        assert_eq!(need(&p, "a"), Some(TypeNeed::Deep));
        let c = p.lookup("b").unwrap().lookup("c").unwrap();
        assert_eq!(c.types_need(), Some(TypeNeed::Shallow));
        assert!(c.types_only());
        // The whole type includes the shallow one but not the reverse.
        assert!(deep.contains(&p) && !p.contains(&deep));
        assert_eq!(c.only_types(), Some(TypeNeed::Shallow));
        assert_eq!(p.only_types(), None);
        // A path through a type node adds one and needs more there.
        let q = Projection::none()
            .insert_type_need(&[], TypeNeed::Shallow)
            .insert_type_need(&path(&["a"]), TypeNeed::Shallow);
        assert_eq!(q.lookup("a").unwrap(), c);
        assert_eq!(q.only_types(), Some(TypeNeed::Deep));
        // All of the data has the type.
        let q = Projection::new(&[path(&["a"])]);
        for p in ["a", "a.b"] {
            let p = q.clone().insert_type_need(&dotted(p), TypeNeed::Deep);
            assert_eq!(p, q);
        }
    }
}
