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

use std::collections::{BTreeMap, BTreeSet};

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
    /// The type of a value itself but not the types of the values in its
    /// unions and options (as under would reveal them), e.g., for
    /// typeof(a), so a reader need not load their tags.  Types subsumes it.
    Shallow,
    /// The demand for a value that is used only through type assertions,
    /// e.g., this.(T).  Its keys are the IDs of the asserted types and each
    /// value is the demand for the value where it has that type (as a type
    /// assertion matches it).  The type of the value is needed (to evaluate
    /// the assertions) but its data is needed only where it has one of the
    /// types.
    Asserts(BTreeMap<i64, Demand>),
    /// The demand for a value of which the inner demand (always keys, types
    /// or shallow) is needed unless the guard calls for all of it: when the
    /// value isn't a record (for an operator such as put that gives an
    /// error wrapping a value that isn't a record), or when it's a record
    /// that may have one of the guard's paths (for rename, which gives an
    /// error wrapping a record whose renamed field would collide).  Go has
    /// no such demand, and its put and rename report errors about values
    /// a scan didn't load (port/DIVERGENCES.md).
    Guarded(Box<Demand>, Guard),
}

/// When a [`Demand::Guarded`] needs all of the value.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Guard {
    /// All of a value that isn't a record.
    pub non_record: bool,
    /// All of a record that may have any of these paths.
    pub has: BTreeSet<Path>,
}

impl Guard {
    fn is_empty(&self) -> bool {
        !self.non_record && self.has.is_empty()
    }

    fn merge(&mut self, g: Guard) {
        self.non_record |= g.non_record;
        self.has.extend(g.has);
    }
}

use Demand::{All, Asserts, Guarded, Keys, Shallow, Types};

/// A demand taken apart.  ([`Demand`] has a `Drop`, so its maps can't be
/// moved out of it by a match.)
enum Parts {
    All,
    Keys(BTreeMap<String, Demand>),
    Types(BTreeMap<String, Demand>),
    Shallow,
    Asserts(BTreeMap<i64, Demand>),
    Guarded(Demand, Guard),
}

fn parts(mut d: Demand) -> Parts {
    match &mut d {
        All => Parts::All,
        Shallow => Parts::Shallow,
        Keys(m) => Parts::Keys(std::mem::take(m)),
        Types(m) => Parts::Types(std::mem::take(m)),
        Asserts(m) => Parts::Asserts(std::mem::take(m)),
        Guarded(inner, g) => {
            Parts::Guarded(std::mem::replace(&mut **inner, All), std::mem::take(g))
        }
    }
}

/// Returns `inner` guarded by `g` (see [`Demand::Guarded`]): all if
/// `inner` is all, and `inner` itself if `g` is empty.
pub fn guarded(inner: Demand, mut g: Guard) -> Demand {
    if g.is_empty() {
        return inner;
    }
    let inner = match parts(inner) {
        Parts::All => return All,
        Parts::Keys(m) => Keys(m),
        Parts::Types(m) => Types(m),
        Parts::Shallow => Shallow,
        // A value used through assertions that is also guarded is used
        // otherwise (see union).
        Parts::Asserts(a) => flatten(a),
        Parts::Guarded(inner, g2) => {
            g.merge(g2);
            inner
        }
    };
    Guarded(Box::new(inner), g)
}

/// Returns the demand of put on its input, where `d` is the demand for
/// its output: all of a value that isn't a record.
pub fn non_record(d: Demand) -> Demand {
    guarded(
        d,
        Guard {
            non_record: true,
            ..Guard::default()
        },
    )
}

/// Returns the demand of rename on its input, where `d` is the demand for
/// its output and `paths` are the paths it renames to: all of a record
/// that may have one of them.
pub fn has_any(d: Demand, paths: impl IntoIterator<Item = Path>) -> Demand {
    guarded(
        d,
        Guard {
            has: paths.into_iter().collect(),
            ..Guard::default()
        },
    )
}

impl Clone for Demand {
    fn clone(&self) -> Self {
        grow(|| match self {
            All => All,
            Keys(m) => Keys(m.clone()),
            Types(m) => Types(m.clone()),
            Shallow => Shallow,
            Asserts(m) => Asserts(m.clone()),
            Guarded(d, g) => Guarded(d.clone(), g.clone()),
        })
    }
}

impl PartialEq for Demand {
    fn eq(&self, other: &Self) -> bool {
        grow(|| match (self, other) {
            (All, All) | (Shallow, Shallow) => true,
            (Keys(a), Keys(b)) | (Types(a), Types(b)) => a == b,
            (Asserts(a), Asserts(b)) => a == b,
            (Guarded(a, g), Guarded(b, h)) => g == h && a == b,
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
            Shallow => f.write_str("Shallow"),
            Asserts(m) => f.debug_tuple("Asserts").field(m).finish(),
            Guarded(d, g) => f.debug_tuple("Guarded").field(d).field(g).finish(),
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
    // The projection of an assertion has no guards.
    Asserts(BTreeMap::from([(type_id, without_guards(d))]))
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

/// Returns the demand for just the type of a value itself (see
/// [`Demand::Shallow`]).
pub fn shallow() -> Demand {
    Shallow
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
        Guarded(..) => {
            let Parts::Guarded(inner, g) = parts(d) else {
                unreachable!()
            };
            guarded(types(inner), g)
        }
        // The types in the value's unions and options are needed to access
        // the rest of what's demanded of it.
        Shallow => types_only(),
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

/// True if `d` is the demand for just a type, shallow or not.
fn is_types_only(d: &Demand) -> bool {
    matches!(d, Types(m) if m.is_empty()) || matches!(d, Shallow)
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
        if let Guarded(..) = a {
            let Parts::Guarded(inner, g) = parts(a) else {
                unreachable!()
            };
            return guarded(delete(inner, b), g);
        }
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
            // The type of a field of a value whose type is needed is
            // implied, but in keys, the type of the field is needed only if
            // it stays.  (Go drops it from keys too, so the type of the
            // rest of a value whose field put sets, e.g., typeof(a) after
            // put a.b:=1, isn't loaded; see port/DIVERGENCES.md.)
            if !is_none(&av) && !(typed && is_types_only(&av)) {
                out.insert(k.clone(), av);
            }
        }
        if typed { Types(out) } else { Keys(out) }
    })
}

/// Returns the union of `demands`.
pub fn union(demands: Vec<Demand>) -> Demand {
    grow(|| {
        if demands.iter().any(|d| matches!(d, Guarded(..))) {
            // The union of the inner demands guarded by all of the guards.
            let mut g = Guard::default();
            let mut inners = Vec::with_capacity(demands.len());
            for d in demands {
                match parts(d) {
                    Parts::Guarded(inner, g2) => {
                        g.merge(g2);
                        inners.push(inner);
                    }
                    Parts::All => return All,
                    Parts::Keys(m) => inners.push(Keys(m)),
                    Parts::Types(m) => inners.push(Types(m)),
                    Parts::Shallow => inners.push(Shallow),
                    Parts::Asserts(a) => inners.push(Asserts(a)),
                }
            }
            return guarded(union(inners), g);
        }
        let demands = match union_asserts(demands) {
            Ok(d) => return d,
            Err(demands) => demands,
        };
        if demands.iter().any(|d| matches!(d, Shallow))
            && demands.iter().all(|d| matches!(d, Shallow) || is_none(d))
        {
            return Shallow;
        }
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
                Parts::Shallow => {
                    typed = true;
                    continue;
                }
                Parts::Guarded(..) => unreachable!("handled above"),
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
        // The value at key exists only if the value is a record, so a
        // guard for a value that isn't one doesn't apply to it.  A path
        // through key guards the value at key by the rest of the path, and
        // the path of key itself needs all of it.  A path through another
        // key (e.g., the other side of a join) needs all of the value at
        // key too, since the error wraps the whole record: whether the
        // path is there isn't known from the value at key.
        Guarded(inner, g) => {
            let mut has = BTreeSet::new();
            for path in &g.has {
                if path.first().map(String::as_str) != Some(key) || path.len() == 1 {
                    return All;
                }
                has.insert(path[1..].to_vec());
            }
            guarded(
                get_key(inner, key),
                Guard {
                    has,
                    ..Guard::default()
                },
            )
        }
        Asserts(a) => get_key(&flatten(a.clone()), key),
        All => All,
        Keys(m) => m.get(key).cloned().unwrap_or_else(none),
        Types(m) => m.get(key).cloned().unwrap_or_else(types_only),
        // The type of a record implies the types of its fields.
        Shallow => Shallow,
    }
}

/// Returns `d` with each demand for types (or for assertions) replaced
/// with a demand for all of the data.
pub fn without_types(d: Demand) -> Demand {
    grow(|| match parts(d) {
        Parts::Keys(m) => Keys(m.into_iter().map(|(k, v)| (k, without_types(v))).collect()),
        Parts::Guarded(inner, g) => guarded(without_types(inner), g),
        _ => All,
    })
}

/// Returns `d` with each demand for assertions replaced with the demand
/// for the type of the value and the data needed by every assertion.
pub fn without_asserts(d: Demand) -> Demand {
    grow(|| match parts(d) {
        Parts::All => All,
        Parts::Shallow => Shallow,
        Parts::Asserts(a) => without_asserts(flatten(a)),
        Parts::Guarded(inner, g) => guarded(without_asserts(inner), g),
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
            Parts::Shallow => return Shallow,
            Parts::Asserts(a) => return without_asserts(Asserts(a)),
            Parts::Guarded(inner, g) => return guarded(without_asserts_on(inner, paths), g),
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

/// Returns `d` with each shallow type (see [`Demand::Shallow`]) replaced
/// with the whole type.  An operator that defuses the values it passes
/// through or changes values in their unions and options (e.g., drop) must
/// use it for the demand for its input, since it needs what a shallow type
/// leaves out.
pub fn without_shallow(d: Demand) -> Demand {
    grow(|| match parts(d) {
        Parts::Shallow => types_only(),
        Parts::Keys(m) => Keys(
            m.into_iter()
                .map(|(k, v)| (k, without_shallow(v)))
                .collect(),
        ),
        Parts::Guarded(inner, g) => guarded(without_shallow(inner), g),
        Parts::Types(m) => Types(m),
        Parts::Asserts(a) => Asserts(a),
        Parts::All => All,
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
            Guarded(inner, _) => p = assert_projection(inner),
            All | Shallow => {}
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
/// included.)  Those of [`shallow_type_fields`] are included.
pub fn type_fields(d: &Demand) -> Vec<Path> {
    let mut fields = Vec::new();
    walk(d, &mut Vec::new(), None, Some(&mut fields));
    fields
}

/// Returns the paths of the values of which `d` needs only the shallow
/// type (see [`Demand::Shallow`]).
pub fn shallow_type_fields(d: &Demand) -> Vec<Path> {
    fn walk(d: &Demand, path: &mut Path, out: &mut Vec<Path>) {
        grow(|| match d {
            Shallow => out.push(path.clone()),
            // The demands in types are never shallow.
            All | Types(_) | Asserts(_) => {}
            Keys(m) => {
                for (k, v) in m {
                    path.push(k.clone());
                    walk(v, path, out);
                    path.pop();
                }
            }
            Guarded(inner, _) => walk(inner, path, out),
        })
    }
    let mut fields = Vec::new();
    walk(d, &mut Vec::new(), &mut fields);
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
            Shallow => {
                if let Some(typ) = typ {
                    typ.push(path.clone());
                }
                return;
            }
            // See assert_projection.
            Asserts(_) => return,
            // See guard_paths.
            Guarded(inner, _) => {
                walk(inner, path, data, typ);
                return;
            }
        };
        for (k, v) in m {
            path.push(k.clone());
            walk(v, path, data.as_deref_mut(), typ.as_deref_mut());
            path.pop();
        }
    })
}

/// Returns `d` with the paths of its guard (see [`Demand::Guarded`])
/// rewritten by `f` for the input of an operator that changes the fields
/// of its values (put or rename): `f` gives the paths in its input that a
/// record has where its output has the path given, or `None` if that
/// can't be known (e.g., the operator creates the path), in which case all
/// of the value is needed.  Guards below the top are for values in fields
/// (from a join's values, see get_key), which such an operator doesn't
/// reach, so they're left as they are.
pub fn map_has(d: Demand, f: impl Fn(&[String]) -> Option<Vec<Path>>) -> Demand {
    let Parts::Guarded(inner, g) = parts(d.clone()) else {
        return d;
    };
    let mut has = BTreeSet::new();
    for path in &g.has {
        match f(path) {
            Some(paths) => has.extend(paths),
            None => return All,
        }
    }
    guarded(
        inner,
        Guard {
            non_record: g.non_record,
            has,
        },
    )
}

/// Returns `d` with each guarded demand replaced with all.
fn without_guards(d: Demand) -> Demand {
    grow(|| match parts(d) {
        Parts::All => All,
        Parts::Shallow => Shallow,
        Parts::Guarded(..) => All,
        Parts::Keys(m) => Keys(m.into_iter().map(|(k, v)| (k, without_guards(v))).collect()),
        Parts::Types(m) => Types(to_types(
            m.into_iter().map(|(k, v)| (k, without_guards(v))).collect(),
        )),
        Parts::Asserts(a) => Asserts(a.into_iter().map(|(k, v)| (k, without_guards(v))).collect()),
    })
}

/// Returns the guards of `d` (see [`Demand::Guarded`]) with the paths of
/// the values they guard, outer guards first.  (The data and types needed
/// otherwise are given by [`fields`] and [`type_fields`].)
pub fn guard_paths(d: &Demand) -> Vec<(Path, Guard)> {
    let mut out = Vec::new();
    walk_guards(d, &mut Vec::new(), &mut out);
    out
}

fn walk_guards(d: &Demand, path: &mut Path, out: &mut Vec<(Path, Guard)>) {
    grow(|| match d {
        All | Shallow | Asserts(_) => {}
        Keys(m) | Types(m) => {
            for (k, v) in m {
                path.push(k.clone());
                walk_guards(v, path, out);
                path.pop();
            }
        }
        Guarded(inner, g) => {
            out.push((path.clone(), g.clone()));
            walk_guards(inner, path, out);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(s: &str) -> Path {
        s.split('.').map(str::to_string).collect()
    }

    fn keys(paths: &[&str]) -> Demand {
        union(
            paths
                .iter()
                .map(|p| path(p).iter().rev().fold(all(), |d, name| key(name, d)))
                .collect(),
        )
    }

    fn has(paths: &[&str]) -> Guard {
        Guard {
            non_record: false,
            has: paths.iter().map(|p| path(p)).collect(),
        }
    }

    #[test]
    fn guards_survive_the_demand_operations() {
        let g = non_record(none());
        assert!(!is_none(&g), "a guard needs the value's kind");
        // Union keeps the guard and unions the inner demands.
        let u = union2(g.clone(), keys(&["a"]));
        assert_eq!(u, guarded(keys(&["a"]), non_record_guard()));
        assert_eq!(union2(u.clone(), all()), All);
        // Delete, types and without_types keep it.
        assert_eq!(delete(u.clone(), &keys(&["a"])), g);
        assert_eq!(types(g.clone()), guarded(types_only(), non_record_guard()));
        assert_eq!(
            without_types(guarded(types_only(), non_record_guard())),
            All
        );
        // The paths of the guards, outer first.
        let nested = guarded(key("a", has_any(none(), [path("b")])), non_record_guard());
        assert_eq!(
            guard_paths(&nested),
            vec![(vec![], non_record_guard()), (path("a"), has(&["b"]))]
        );
        // The fields and types ignore the guards.
        assert_eq!(fields(&u), vec![path("a")]);
    }

    fn non_record_guard() -> Guard {
        Guard {
            non_record: true,
            ..Guard::default()
        }
    }

    #[test]
    fn get_key_of_a_guard() {
        let d = guarded(keys(&["a.x", "b"]), {
            let mut g = has(&["a.y"]);
            g.non_record = true;
            g
        });
        // A field exists only in a record, and a path through it guards
        // it by the rest of the path.
        assert_eq!(get_key(&d, "a"), guarded(keys(&["x"]), has(&["y"])));
        assert_eq!(get_key(&d, "b"), All);
        // A path through another field needs all of this one.
        let d = guarded(keys(&["a.x", "b"]), has(&["a.y", "c.z"]));
        assert_eq!(get_key(&d, "a"), All);
        // A path that's the field itself needs all of the value.
        assert_eq!(get_key(&has_any(keys(&["b"]), [path("a")]), "a"), All);
    }

    #[test]
    fn map_has_rewrites_or_needs_all() {
        let d = has_any(keys(&["a"]), [path("x.y")]);
        let moved = map_has(d.clone(), |p| {
            Some(vec![[vec!["w".to_string()], p.to_vec()].concat()])
        });
        assert_eq!(moved, has_any(keys(&["a"]), [path("w.x.y")]));
        assert_eq!(map_has(d, |_| None), All);
        // Without a guard at the top, nothing changes.
        assert_eq!(map_has(keys(&["a"]), |_| None), keys(&["a"]));
    }

    #[test]
    fn delete_keeps_the_type_of_a_field_needed_for_its_type() {
        // typeof(a) after put a.b:=...: the type of a is still needed.
        let d = key("a", types_only());
        assert_eq!(delete(d.clone(), &keys(&["a.b"])), d);
        // Where the parent needs types, the field's type is implied.
        let d = types(key("a", types(key("c", all()))));
        assert_eq!(delete(d, &keys(&["a.c"])), types_only());
    }

    #[test]
    fn shallow_types() {
        let at = |p: &str, d: Demand| path(p).iter().rev().fold(d, |d, name| key(name, d));
        let strs = |ps: Vec<Path>| ps.iter().map(|p| p.join(".")).collect::<Vec<_>>();
        // The demand and its fields, type fields and shallow type fields.
        type Paths<'a> = &'a [&'a str];
        let cases: Vec<(Demand, Paths, Paths, Paths)> = vec![
            // typeof(this)
            (shallow(), &[], &[""], &[""]),
            // typeof(this), typeof(under(this))
            (union2(shallow(), types_only()), &[], &[""], &[]),
            // typeof(a), typeof(b)
            (
                union2(at("a", shallow()), at("b", shallow())),
                &[],
                &["a", "b"],
                &["a", "b"],
            ),
            // typeof(a), typeof(under(a.b)) (the type of a implies that of a.b)
            (
                union2(at("a", shallow()), at("a.b", types_only())),
                &[],
                &["a"],
                &[],
            ),
            // typeof(a), a.b
            (
                union2(at("a", shallow()), keys(&["a.b"])),
                &["a.b"],
                &["a"],
                &[],
            ),
            // typeof(a), a
            (union2(at("a", shallow()), keys(&["a"])), &["a"], &[], &[]),
            // A guard doesn't change what's needed otherwise.
            (
                non_record(union2(at("a", shallow()), keys(&["b"]))),
                &["b"],
                &["a"],
                &["a"],
            ),
        ];
        for (d, data, types, shallow) in cases {
            assert_eq!(strs(fields(&d)), data, "{d:?}");
            assert_eq!(strs(type_fields(&d)), types, "{d:?}");
            assert_eq!(strs(shallow_type_fields(&d)), shallow, "{d:?}");
        }
        assert_eq!(get_key(&shallow(), "x"), shallow());
        assert_eq!(without_types(shallow()), All);
        assert_eq!(types(shallow()), types_only());
        // An assertion needs the type of the value.
        assert_eq!(union2(assert(1, all()), shallow()), assert(1, all()));
        assert_eq!(
            without_shallow(non_record(at("a.b", shallow()))),
            non_record(at("a.b", types_only()))
        );
    }
}
