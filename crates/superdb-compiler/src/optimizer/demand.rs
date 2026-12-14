//! Demand: what of a value is needed.
//!
//! Go: `compiler/optimizer/demand/demand.go`.  Go's `Demand` interface is
//! the enum [`Demand`], whose maps are `BTreeMap`s, so the paths that
//! [`fields`] and [`type_fields`] return are in key order where Go's are
//! in its random map order.  (The order of a projection doesn't matter.)
//!
//! A demand nests as deep as the paths it holds, so the functions here
//! that recurse through one run with stack to spare, and so do `Clone`,
//! `PartialEq` and `Drop`.

use std::collections::BTreeMap;

use crate::semantic::{grow, stack_low};

use super::projection_tree::{Projection, ProjectionNode, new_projection_maybe};

type Path = Vec<String>;

pub enum Demand {
    /// All of the value.
    All,
    /// The fields of a record that are in the map, each with its demand.
    /// No value is none.
    Keys(BTreeMap<String, Demand>),
    /// The type of a value, i.e., the types of all of its fields
    /// (recursively) but none of their data, except that the data of the
    /// keys in the map are also needed.  The values in the map are always
    /// all or a non-empty types, as the type of a value implies the types
    /// of its fields.
    Types(BTreeMap<String, Demand>),
    /// The demand for a value that is used only through type assertions,
    /// e.g., this.(T).  Its keys are the IDs of the asserted types and each
    /// value is the demand for the value where it has that type (as a type
    /// assertion matches it).  The type of the value is needed (to evaluate
    /// the assertions) but its data is needed only where it has one of the
    /// types.
    Asserts(BTreeMap<i64, Demand>),
}

use Demand::{All, Asserts, Keys, Types};

/// A demand taken apart.  ([`Demand`] has a `Drop`, so its maps can't be
/// moved out of it by a match.)
enum Parts {
    All,
    Keys(BTreeMap<String, Demand>),
    Types(BTreeMap<String, Demand>),
    Asserts(BTreeMap<i64, Demand>),
}

fn parts(mut d: Demand) -> Parts {
    match &mut d {
        All => Parts::All,
        Keys(m) => Parts::Keys(std::mem::take(m)),
        Types(m) => Parts::Types(std::mem::take(m)),
        Asserts(m) => Parts::Asserts(std::mem::take(m)),
    }
}

impl Clone for Demand {
    fn clone(&self) -> Self {
        grow(|| match self {
            All => All,
            Keys(m) => Keys(m.clone()),
            Types(m) => Types(m.clone()),
            Asserts(m) => Asserts(m.clone()),
        })
    }
}

impl PartialEq for Demand {
    fn eq(&self, other: &Self) -> bool {
        grow(|| match (self, other) {
            (All, All) => true,
            (Keys(a), Keys(b)) | (Types(a), Types(b)) => a == b,
            (Asserts(a), Asserts(b)) => a == b,
            _ => false,
        })
    }
}

impl std::fmt::Debug for Demand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        grow(|| match self {
            All => f.write_str("All"),
            Keys(m) => f.debug_tuple("Keys").field(m).finish(),
            Types(m) => f.debug_tuple("Types").field(m).finish(),
            Asserts(m) => f.debug_tuple("Asserts").field(m).finish(),
        })
    }
}

impl Drop for Demand {
    fn drop(&mut self) {
        if stack_low() {
            let d = std::mem::replace(self, All);
            stacker::grow(crate::semantic::STACK_SEGMENT, move || drop(d));
        }
    }
}

/// Returns the demand for a value used only through a type assertion of
/// the type with ID `type_id`, where `d` is the demand for the asserted
/// value.
pub fn assert(type_id: i64, d: Demand) -> Demand {
    Asserts(BTreeMap::from([(type_id, d)]))
}

pub fn none() -> Demand {
    Keys(BTreeMap::new())
}

pub fn all() -> Demand {
    All
}

/// Returns the demand for just the type of a value.
pub fn types_only() -> Demand {
    Types(BTreeMap::new())
}

/// Returns the demand for the type of a value plus the data in `d`.
pub fn types(d: Demand) -> Demand {
    match d {
        Keys(_) => {
            let Parts::Keys(m) = parts(d) else {
                unreachable!()
            };
            Types(to_types(m))
        }
        // An assertion needs the type of the value.
        d => d,
    }
}

fn to_types(m: BTreeMap<String, Demand>) -> BTreeMap<String, Demand> {
    grow(|| {
        let mut out = BTreeMap::new();
        for (k, v) in m {
            let v = types(v);
            // The types of the fields are implied by the type of the value
            // so a field that needs only types is dropped.
            if !is_types_only(&v) {
                out.insert(k, v);
            }
        }
        out
    })
}

fn is_types_only(d: &Demand) -> bool {
    matches!(d, Types(m) if m.is_empty())
}

pub fn is_none(d: &Demand) -> bool {
    matches!(d, Keys(m) if m.is_empty())
}

pub fn is_all(d: &Demand) -> bool {
    matches!(d, All)
}

pub fn key(key: &str, value: Demand) -> Demand {
    if is_none(&value) {
        return value;
    }
    Keys(BTreeMap::from([(key.to_string(), value)]))
}

/// Deletes the entries in `b` from `a`.  If `a` is a demand for types, the
/// types of the deleted entries are still needed (as part of the type of
/// `a`) but their data is not.
pub fn delete(a: Demand, b: &Demand) -> Demand {
    grow(|| {
        let Keys(bb) = b else {
            return a;
        };
        if !matches!(a, Keys(_) | Types(_)) {
            return a;
        }
        let (mut out, typed) = match parts(a) {
            Parts::Keys(m) => (m, false),
            Parts::Types(m) => (m, true),
            _ => unreachable!(),
        };
        for (k, bv) in bb {
            let Some(av) = out.remove(k) else {
                continue;
            };
            if is_all(bv) {
                continue;
            }
            let av = delete(av, bv);
            if !is_none(&av) && !is_types_only(&av) {
                out.insert(k.clone(), av);
            }
        }
        if typed { Types(out) } else { Keys(out) }
    })
}

/// Returns the union of `demands`.
pub fn union(demands: Vec<Demand>) -> Demand {
    grow(|| {
        let demands = match union_asserts(demands) {
            Ok(d) => return d,
            Err(demands) => demands,
        };
        let mut out: BTreeMap<String, Demand> = BTreeMap::new();
        let mut typed = false;
        for d in demands {
            let m = match parts(d) {
                Parts::All => return All,
                Parts::Keys(m) => m,
                Parts::Types(m) => {
                    typed = true;
                    m
                }
                Parts::Asserts(a) => {
                    // The value is used other than through assertions.
                    let Parts::Types(f) = parts(flatten(a)) else {
                        return All;
                    };
                    typed = true;
                    f
                }
            };
            for (k, v) in m {
                let v = match out.remove(&k) {
                    Some(v2) => union(vec![v, v2]),
                    None => v,
                };
                out.insert(k, v);
            }
        }
        if typed {
            Types(to_types(out))
        } else {
            Keys(out)
        }
    })
}

/// The union of two demands.
pub fn union2(a: Demand, b: Demand) -> Demand {
    union(vec![a, b])
}

/// Returns the union of `demands` if each demand is for assertions, types
/// only, or none (and at least one is for assertions), and otherwise
/// returns `demands`.
fn union_asserts(demands: Vec<Demand>) -> Result<Demand, Vec<Demand>> {
    // An assertion needs the type of the value so it subsumes types only.
    let applies = demands.iter().any(|d| matches!(d, Asserts(_)))
        && demands
            .iter()
            .all(|d| matches!(d, Asserts(_)) || is_none(d) || is_types_only(d));
    if !applies {
        return Err(demands);
    }
    let mut out: BTreeMap<i64, Demand> = BTreeMap::new();
    for d in demands {
        if let Parts::Asserts(a) = parts(d) {
            for (id, v) in a {
                let v = match out.remove(&id) {
                    Some(v2) => union(vec![v, v2]),
                    None => v,
                };
                out.insert(id, v);
            }
        }
    }
    Ok(Asserts(out))
}

/// Returns the demand for the data of a value used only through assertions
/// when the value is also used otherwise: the type of the value and the
/// data needed for every assertion.
fn flatten(a: BTreeMap<i64, Demand>) -> Demand {
    grow(|| {
        let mut d = types_only();
        for (_, v) in a {
            d = union(vec![d, types(without_asserts(v))]);
        }
        d
    })
}

pub fn get_key(d: &Demand, key: &str) -> Demand {
    match d {
        Asserts(a) => get_key(&flatten(a.clone()), key),
        All => All,
        Keys(m) => m.get(key).cloned().unwrap_or_else(none),
        Types(m) => m.get(key).cloned().unwrap_or_else(types_only),
    }
}

/// Returns `d` with each demand for types (or for assertions) replaced
/// with a demand for all of the data.
pub fn without_types(d: Demand) -> Demand {
    grow(|| match parts(d) {
        Parts::Keys(m) => Keys(m.into_iter().map(|(k, v)| (k, without_types(v))).collect()),
        _ => All,
    })
}

/// Returns `d` with each demand for assertions replaced with the demand
/// for the type of the value and the data needed by every assertion.
pub fn without_asserts(d: Demand) -> Demand {
    grow(|| match parts(d) {
        Parts::All => All,
        Parts::Asserts(a) => without_asserts(flatten(a)),
        Parts::Keys(m) => Keys(
            m.into_iter()
                .map(|(k, v)| (k, without_asserts(v)))
                .collect(),
        ),
        Parts::Types(m) => Types(to_types(
            m.into_iter()
                .map(|(k, v)| (k, without_asserts(v)))
                .collect(),
        )),
    })
}

/// Returns `d` with the demands for assertions replaced (see
/// [`without_asserts`]) for the values whose types change when the values
/// at `paths` change: the value of `d`, the values on the paths, and the
/// values within the values at the paths.  An operator that changes the
/// values at paths (e.g., put) must use it for the demand of its output,
/// since a value may have an asserted type in the output but not in the
/// input.
pub fn without_asserts_on(d: Demand, paths: &[&[String]]) -> Demand {
    grow(|| {
        if paths.is_empty() {
            return d;
        }
        let (m, typed) = match parts(d) {
            Parts::All => return All,
            Parts::Asserts(a) => return without_asserts(Asserts(a)),
            Parts::Keys(m) => (m, false),
            Parts::Types(m) => (m, true),
        };
        let mut out = BTreeMap::new();
        for (k, mut v) in m {
            let mut tails: Vec<&[String]> = Vec::new();
            for path in paths {
                if !path.is_empty() && path[0] == k {
                    if path.len() == 1 {
                        v = without_asserts(v);
                    } else {
                        tails.push(&path[1..]);
                    }
                }
            }
            out.insert(k, without_asserts_on(v, &tails));
        }
        if typed {
            Types(to_types(out))
        } else {
            Keys(out)
        }
    })
}

/// Returns the projection of the data and types needed by `d`, or `None`
/// if all of the data is needed.
pub fn projection(d: &Demand) -> Option<Projection> {
    if is_all(d) {
        return None;
    }
    new_projection_maybe(true, &fields(d), &type_fields(d), assert_projection(d))
}

/// Returns the projection of the values needed only through assertions
/// (see [`Projection`]), whose nodes lead to assertion nodes, or `None` if
/// there are no such values.  (The data and types needed by `d` otherwise
/// are given by [`fields`] and [`type_fields`].)  The projection of each
/// assertion node needs the type of the asserted value so that the
/// projected value keeps it for the assertion to match.
pub fn assert_projection(d: &Demand) -> Option<Projection> {
    grow(|| {
        let mut p: Option<Projection> = None;
        match d {
            Asserts(a) => {
                for (id, v) in a {
                    p.get_or_insert_with(Vec::new).push(ProjectionNode {
                        name: String::new(),
                        proj: projection(&types(v.clone())),
                        types: false,
                        assert: true,
                        type_id: *id,
                    });
                }
            }
            Keys(m) | Types(m) => p = key_asserts(m),
            All => {}
        }
        p
    })
}

fn key_asserts(m: &BTreeMap<String, Demand>) -> Option<Projection> {
    let mut p: Option<Projection> = None;
    for (k, v) in m {
        if let Some(proj) = assert_projection(v) {
            p.get_or_insert_with(Vec::new).push(ProjectionNode {
                name: k.clone(),
                proj: Some(proj),
                types: false,
                assert: false,
                type_id: 0,
            });
        }
    }
    p
}

/// Returns the paths of the data needed by `d`.
pub fn fields(d: &Demand) -> Vec<Path> {
    let mut fields = Vec::new();
    walk(d, &mut Vec::new(), Some(&mut fields), None);
    fields
}

/// Returns the paths of the values whose types are needed by `d`.  (The
/// types of the values in [`fields`] are also needed but are not
/// included.)
pub fn type_fields(d: &Demand) -> Vec<Path> {
    let mut fields = Vec::new();
    walk(d, &mut Vec::new(), None, Some(&mut fields));
    fields
}

fn walk(
    d: &Demand,
    path: &mut Path,
    mut data: Option<&mut Vec<Path>>,
    mut typ: Option<&mut Vec<Path>>,
) {
    grow(|| {
        let m = match d {
            All => {
                if let Some(data) = data
                    && !path.is_empty()
                {
                    data.push(path.clone());
                }
                return;
            }
            Keys(m) => m,
            Types(m) => {
                if let Some(typ) = typ.as_deref_mut() {
                    typ.push(path.clone());
                }
                m
            }
            // See assert_projection.
            Asserts(_) => return,
        };
        for (k, v) in m {
            path.push(k.clone());
            walk(v, path, data.as_deref_mut(), typ.as_deref_mut());
            path.pop();
        }
    })
}
