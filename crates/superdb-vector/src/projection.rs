//! Projections: the trees of record fields to load from storage.
//!
//! Go source: `pkg/field/projection.go`, `pkg/field/projection_test.go`.
//! Go's `Projection` is a slice whose nil value means all of the data; here
//! that's [`Projection::all`], an inner `None`, and Go's `len(p)` is
//! [`Projection::len`], which is 0 for both.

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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Projection(Option<Vec<ProjectionNode>>);

/// A node of a [`Projection`] (Go's `field.ProjectionNode`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectionNode {
    /// The field name.
    pub name: String,
    /// The projection of the field's value.
    pub proj: Projection,
    /// True for a type node.
    pub types: bool,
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
    pub fn types() -> ProjectionNode {
        ProjectionNode {
            types: true,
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
        Projection(None)
    }

    /// None of the data (Go's empty, non-nil projection).
    pub fn none() -> Projection {
        Projection(Some(Vec::new()))
    }

    /// The projection of `nodes`.
    pub fn of(nodes: Vec<ProjectionNode>) -> Projection {
        Projection(Some(nodes))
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

    /// Returns true for [`Projection::all`] (Go's `p == nil`).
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
                self.push(ProjectionNode::types());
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

    fn index(&self, name: &str) -> Option<usize> {
        self.nodes()
            .iter()
            .position(|n| !n.types && !n.assert && n.name == name)
    }

    /// Go's `Lookup`: the projection of the node named `name`.
    pub fn lookup(&self, name: &str) -> Option<&Projection> {
        self.index(name).map(|i| &self.nodes()[i].proj)
    }

    /// Go's `HasTypes`: true if there's a type node.
    pub fn has_types(&self) -> bool {
        self.nodes().iter().any(|n| n.types)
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
        self.len() == 1 && self.nodes()[0].types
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
            if qn.types {
                if !self.has_types() {
                    return false;
                }
                continue;
            }
            // Go's map of names keeps the last node of a name.
            let p = self
                .nodes()
                .iter()
                .rev()
                .find(|n| !n.types && n.name == qn.name);
            match p {
                Some(p) if p.proj.contains(&qn.proj) => {}
                _ => return false,
            }
        }
        true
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
            if n.types || n.assert {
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
            .any(|n| n.types || n.assert || n.proj.has_types_anywhere())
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
            if n.types {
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
                Projection::of(vec![ProjectionNode::types()]),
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
    fn contains() {
        let ab = Projection::new(&[path(&["a", "b"])]);
        let a = Projection::new(&[path(&["a"])]);
        assert!(a.contains(&ab));
        assert!(!ab.contains(&a));
        assert!(Projection::all().contains(&a));
        assert!(!a.contains(&Projection::all()));
        assert!(a.contains(&Projection::none()));
    }
}
