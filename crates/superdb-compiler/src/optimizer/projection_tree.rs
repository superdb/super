//! Projection trees: the parts of Go's `pkg/field/projection.go` that the
//! optimizer uses to flatten the projections of type assertions into the
//! DAG's [`AssertPath`]s.
//!
//! Go's `Projection` is a slice whose nil value (all of a value's data)
//! differs from its empty value (none of it), so here a projection that
//! may be nil is an `Option<Projection>`.

use superdb_dag::AssertPath;

use crate::semantic::{STACK_SEGMENT, grow, stack_low};

type Path = Vec<String>;

pub type Projection = Vec<ProjectionNode>;

/// Go's `field.ProjectionNode`.  A tree of them nests as deep as the paths
/// it holds, so `Clone` and `Drop` run with stack to spare.
pub struct ProjectionNode {
    pub name: String,
    pub proj: Option<Projection>,
    pub types: bool,
    /// True for an assertion node, whose asserted type has the ID
    /// `type_id`.
    pub assert: bool,
    pub type_id: i64,
}

impl Clone for ProjectionNode {
    fn clone(&self) -> Self {
        grow(|| ProjectionNode {
            name: self.name.clone(),
            proj: self.proj.clone(),
            types: self.types,
            assert: self.assert,
            type_id: self.type_id,
        })
    }
}

impl Drop for ProjectionNode {
    fn drop(&mut self) {
        if stack_low()
            && let Some(proj) = self.proj.take()
        {
            stacker::grow(STACK_SEGMENT, move || drop(proj));
        }
    }
}

impl ProjectionNode {
    fn named(name: &str) -> ProjectionNode {
        ProjectionNode {
            name: name.to_string(),
            proj: None,
            types: false,
            assert: false,
            type_id: 0,
        }
    }
}

/// Go's `NewProjection`.
fn new_projection(paths: &[Path]) -> Option<Projection> {
    let mut p = None;
    for path in paths {
        p = insert_path(p, path);
    }
    p
}

/// Go's `NewProjectionMaybe`.
pub fn new_projection_maybe(
    has_projection: bool,
    paths: &[Path],
    type_paths: &[Path],
    asserts: Option<Projection>,
) -> Option<Projection> {
    if !has_projection {
        return None;
    }
    if paths.is_empty() && type_paths.is_empty() && asserts.as_ref().is_none_or(|a| a.is_empty()) {
        return Some(Vec::new());
    }
    let mut p = new_projection(paths);
    for path in type_paths {
        p = insert_type_path(p, path);
    }
    insert_asserts(p, asserts.as_deref().unwrap_or_default())
}

fn insert_asserts(p: Option<Projection>, q: &[ProjectionNode]) -> Option<Projection> {
    grow(|| {
        if q.is_empty() {
            return p;
        }
        let mut p = p.unwrap_or_default();
        for node in q {
            if node.assert {
                p.push(node.clone());
                continue;
            }
            match index(&p, &node.name) {
                None => p.push(node.clone()),
                Some(i) => {
                    if p[i].proj.is_some() {
                        let sub = p[i].proj.take();
                        p[i].proj = insert_asserts(sub, node.proj.as_deref().unwrap_or_default());
                    }
                }
            }
        }
        Some(p)
    })
}

fn insert_path(p: Option<Projection>, path: &[String]) -> Option<Projection> {
    grow(|| {
        if path.is_empty() {
            return None;
        }
        let mut p = p.unwrap_or_default();
        let i = match index(&p, &path[0]) {
            Some(i) => i,
            None => {
                p.push(ProjectionNode::named(&path[0]));
                p.len() - 1
            }
        };
        let sub = p[i].proj.take();
        p[i].proj = insert_path(sub, &path[1..]);
        Some(p)
    })
}

fn insert_type_path(p: Option<Projection>, path: &[String]) -> Option<Projection> {
    grow(|| {
        let mut p = p.unwrap_or_default();
        if path.is_empty() {
            if !has_types(&p) {
                let mut n = ProjectionNode::named("");
                n.types = true;
                p.push(n);
            }
            return Some(p);
        }
        let i = match index(&p, &path[0]) {
            Some(i) if p[i].proj.is_none() => return Some(p),
            Some(i) => i,
            None => {
                p.push(ProjectionNode::named(&path[0]));
                p.len() - 1
            }
        };
        let sub = p[i].proj.take();
        p[i].proj = insert_type_path(sub, &path[1..]);
        Some(p)
    })
}

fn index(p: &[ProjectionNode], name: &str) -> Option<usize> {
    p.iter()
        .position(|n| !n.types && !n.assert && n.name == name)
}

fn has_types(p: &[ProjectionNode]) -> bool {
    p.iter().any(|n| n.types)
}

/// Go's `FlattenAsserts`.
pub fn flatten_asserts(p: Option<&[ProjectionNode]>) -> Vec<AssertPath> {
    let mut out = Vec::new();
    flatten(p.unwrap_or_default(), &[], -1, &mut out);
    out
}

fn flatten(p: &[ProjectionNode], path: &[String], parent: i64, out: &mut Vec<AssertPath>) {
    grow(|| {
        for node in p {
            if !node.assert {
                let mut child = path.to_vec();
                child.push(node.name.clone());
                flatten(
                    node.proj.as_deref().unwrap_or_default(),
                    &child,
                    parent,
                    out,
                );
                continue;
            }
            let i = out.len();
            out.push(AssertPath {
                parent,
                path: path.to_vec(),
                type_id: node.type_id,
                has_projection: node.proj.is_some(),
                projection: Vec::new(),
                type_projection: Vec::new(),
            });
            if let Some(proj) = &node.proj {
                let mut fields = Vec::new();
                let mut type_fields = Vec::new();
                let asserts = split(proj, &[], &mut fields, &mut type_fields);
                out[i].projection = fields;
                out[i].type_projection = type_fields;
                flatten(&asserts, &[], i as i64, out);
            }
        }
    })
}

fn split(
    p: &[ProjectionNode],
    path: &[String],
    fields: &mut Vec<Path>,
    type_fields: &mut Vec<Path>,
) -> Projection {
    grow(|| {
        let mut out = Vec::new();
        for node in p {
            if node.types {
                type_fields.push(path.to_vec());
            } else if node.assert {
                out.push(node.clone());
            } else {
                let mut child = path.to_vec();
                child.push(node.name.clone());
                match &node.proj {
                    None => fields.push(child),
                    Some(proj) => {
                        let sub = split(proj, &child, fields, type_fields);
                        if !sub.is_empty() {
                            let mut n = ProjectionNode::named(&node.name);
                            n.proj = Some(sub);
                            out.push(n);
                        }
                    }
                }
            }
        }
        out
    })
}
