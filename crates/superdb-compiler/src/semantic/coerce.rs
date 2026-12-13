//! The comparison rules the type checker shares with the runtime.
//!
//! Go: `runtime/sam/expr/coerce/compare.go` and `promote.go` (the parts
//! the checker uses) and `function.SuperChecker`.  The runtime's port
//! should replace these once it lands.

use std::collections::HashMap;

use superdb::{Context, Primitive, Type};

/// Go's `coerce.Under`: typ without its names and super types.
pub fn under(typ: &Type) -> Type {
    let mut t = typ.clone();
    loop {
        t = match &t {
            Type::Named(n) => n.inner().clone(),
            Type::Ref(r) => r.1.clone(),
            Type::Super(s) => {
                if *s.wrapped() == Type::ALL {
                    return Type::ANY;
                }
                s.wrapped().clone()
            }
            _ => return t,
        };
    }
}

/// Go's `coerce.IsUnknown`.
pub fn is_unknown(typ: &Type) -> bool {
    *typ == Type::ANY || typ.is_super_all()
}

fn id(t: &Type) -> u32 {
    t.id()
}

pub fn is_integer(id: u32) -> bool {
    id <= Primitive::Int128 as u32
}

pub fn is_number(id: u32) -> bool {
    id <= Primitive::Float64 as u32
}

pub fn is_float(id: u32) -> bool {
    id >= Primitive::Float16 as u32 && id <= Primitive::Float64 as u32
}

fn is_signed(id: u32) -> bool {
    id >= Primitive::Int8 as u32 && id <= Primitive::Time as u32
}

fn is_unsigned(id: u32) -> bool {
    id <= Primitive::Uint128 as u32
}

fn is_numeric(id: u32) -> bool {
    is_integer(id) || is_float(id)
}

fn promote_float(id: u32) -> u32 {
    use Primitive::*;
    match Primitive::from_id(id) {
        Some(Uint8 | Uint16 | Int8 | Int16) => Float16 as u32,
        Some(Uint32 | Int32) => Float32 as u32,
        _ => Float64 as u32,
    }
}

fn promote_int(id: u32) -> u32 {
    use Primitive::*;
    match Primitive::from_id(id) {
        Some(Uint8) => Int8 as u32,
        Some(Uint16) => Int16 as u32,
        Some(Uint32) => Int32 as u32,
        Some(Uint64) => Int64 as u32,
        Some(Uint128) => Int128 as u32,
        _ => id,
    }
}

/// Go's `coerce.Promote` for values without bodies (as the checker calls it).
fn promote(aid: u32, bid: u32) -> Option<u32> {
    let null = Primitive::Null as u32;
    let (mut aid, mut bid) = (aid, bid);
    if aid == bid {
        return Some(aid);
    }
    if aid == null {
        return Some(bid);
    }
    if bid == null {
        return Some(aid);
    }
    if !is_number(aid) || !is_number(bid) {
        return None;
    }
    if is_float(aid) {
        if !is_float(bid) {
            bid = promote_float(bid);
        }
    } else if is_float(bid) {
        if !is_float(aid) {
            aid = promote_float(aid);
        }
    } else if is_signed(aid) {
        if is_unsigned(bid) {
            bid = promote_int(bid);
        }
    } else if is_signed(bid) && is_unsigned(aid) {
        aid = promote_int(aid);
    }
    Some(aid.max(bid))
}

/// Go's `function.SuperChecker`.
#[derive(Default)]
pub struct SuperChecker {
    seen: HashMap<Type, bool>,
}

impl SuperChecker {
    pub fn check(&mut self, typ: &Type) -> bool {
        if let Some(&b) = self.seen.get(typ) {
            return b;
        }
        let has = match typ {
            Type::Record(r) => r.iter().any(|f| self.check(&f.ty)),
            Type::Array(t) | Type::Set(t) | Type::Error(t) | Type::Option(t) => {
                self.check(t.wrapped())
            }
            Type::Union(u) => u.iter().any(|t| self.check(t)),
            Type::Map(m) => self.check(&m.0) || self.check(&m.1),
            Type::Super(_) => true,
            _ => false,
        };
        self.seen.insert(typ.clone(), has);
        has
    }
}

fn is_super(typ: &Type) -> bool {
    matches!(typ.under(), Type::Super(_))
}

fn union_types(typ: &Type) -> Vec<Type> {
    match typ {
        Type::Union(u) => u.iter().cloned().collect(),
        t => vec![t.clone()],
    }
}

fn without_null(sctx: &Context, typ: &Type) -> (Option<Type>, bool) {
    if *typ == Type::NULL {
        return (None, true);
    }
    let Type::Union(u) = typ else {
        return (Some(typ.clone()), false);
    };
    if !u.contains(&Type::NULL) {
        return (Some(typ.clone()), false);
    }
    let types: Vec<Type> = u.iter().filter(|t| **t != Type::NULL).cloned().collect();
    if types.len() == 1 {
        return (Some(types[0].clone()), true);
    }
    (Some(sctx.must_lookup_type_union(&types)), true)
}

fn nullable(sctx: &Context, typ: &Type) -> Type {
    if let Type::Union(u) = typ {
        if u.contains(&Type::NULL) {
            return typ.clone();
        }
        let mut types: Vec<Type> = u.iter().cloned().collect();
        types.push(Type::NULL);
        return sctx.must_lookup_type_union(&types);
    }
    sctx.must_lookup_type_union(&[typ.clone(), Type::NULL])
}

/// Go's `coerce.ComparisonType`.
pub fn comparison_type(sctx: &Context, sc: &mut SuperChecker, a: &Type, b: &Type) -> Option<Type> {
    super::grow(|| comparison_type_inner(sctx, sc, a, b))
}

fn comparison_type_inner(
    sctx: &Context,
    sc: &mut SuperChecker,
    a: &Type,
    b: &Type,
) -> Option<Type> {
    if a == b && !sc.check(a) {
        return Some(a.clone());
    }
    if is_unknown(a) || is_unknown(b) {
        return Some(Type::ANY);
    }
    let (a_fused, b_fused) = (is_super(a), is_super(b));
    let (a, b) = (under(a), under(b));
    if is_unknown(&a) || is_unknown(&b) {
        return Some(Type::ANY);
    }
    if a_fused || b_fused {
        let fa = if a_fused {
            union_types(&a)
        } else {
            vec![a.clone()]
        };
        let fb = if b_fused {
            union_types(&b)
        } else {
            vec![b.clone()]
        };
        for ta in &fa {
            for tb in &fb {
                comparison_type(sctx, sc, ta, tb)?;
            }
        }
        return Some(Type::ANY);
    }
    if a == b && !sc.check(&a) {
        return Some(a);
    }
    if a == Type::NONE {
        return Some(b);
    }
    if b == Type::NONE {
        return Some(a);
    }
    let (an, a_null) = without_null(sctx, &a);
    let (bn, b_null) = without_null(sctx, &b);
    if a_null || b_null {
        let (an, bn) = match (an, bn) {
            (None, None) => return Some(Type::NULL),
            (None, Some(b)) => (b.clone(), b),
            (Some(a), None) => (a.clone(), a),
            (Some(a), Some(b)) => (a, b),
        };
        let typ = comparison_type(sctx, sc, &an, &bn)?;
        if is_unknown(&typ) {
            return Some(typ);
        }
        return Some(nullable(sctx, &typ));
    }
    if is_numeric(id(&a)) && is_numeric(id(&b)) {
        let pid = promote(id(&a), id(&b))?;
        return Primitive::from_id(pid).map(Type::Primitive);
    }
    if matches!(a, Type::Union(_)) || matches!(b, Type::Union(_)) {
        return union_comparison_type(sctx, sc, &a, &b);
    }
    match (&a, &b) {
        (Type::Record(ra), Type::Record(rb)) => {
            if ra.len() != rb.len() {
                return None;
            }
            let mut unknown = false;
            let mut fields = Vec::with_capacity(ra.len());
            for (fa, fb) in ra.iter().zip(rb.iter()) {
                if fa.name != fb.name {
                    return None;
                }
                let typ = comparison_type(sctx, sc, &fa.ty, &fb.ty)?;
                unknown = unknown || is_unknown(&typ);
                fields.push(superdb::Field::new(fa.name.clone(), typ));
            }
            if unknown {
                return Some(Type::ANY);
            }
            sctx.lookup_type_record(fields).ok()
        }
        (Type::Array(x), Type::Array(y)) => {
            let typ = comparison_type(sctx, sc, x.wrapped(), y.wrapped())?;
            if is_unknown(&typ) {
                return Some(typ);
            }
            Some(sctx.lookup_type_array(&typ))
        }
        (Type::Set(x), Type::Set(y)) => {
            let typ = comparison_type(sctx, sc, x.wrapped(), y.wrapped())?;
            if is_unknown(&typ) {
                return Some(typ);
            }
            Some(sctx.lookup_type_set(&typ))
        }
        (Type::Map(x), Type::Map(y)) => {
            let key = comparison_type(sctx, sc, &x.0, &y.0)?;
            let val = comparison_type(sctx, sc, &x.1, &y.1)?;
            if is_unknown(&key) || is_unknown(&val) {
                return Some(Type::ANY);
            }
            Some(sctx.lookup_type_map(&key, &val))
        }
        (Type::Option(x), Type::Option(y)) => {
            let typ = comparison_type(sctx, sc, x.wrapped(), y.wrapped())?;
            if is_unknown(&typ) {
                return Some(typ);
            }
            Some(sctx.lookup_type_option(&typ))
        }
        _ => None,
    }
}

fn union_comparison_type(
    sctx: &Context,
    sc: &mut SuperChecker,
    a: &Type,
    b: &Type,
) -> Option<Type> {
    let a_types = union_types(a);
    let mut types = a_types.clone();
    let mut shared = false;
    'next: for tb in union_types(b) {
        for ta in &a_types {
            let Some(typ) = comparison_type(sctx, sc, ta, &tb) else {
                continue;
            };
            if is_unknown(&typ) {
                return Some(Type::ANY);
            }
            if typ == *ta && typ == tb {
                shared = true;
                continue 'next;
            }
        }
        types.push(tb);
    }
    if !shared {
        return None;
    }
    sctx.lookup_type_union(&types)
}

/// Go's `coerce.Containable`.
pub fn containable(sctx: &Context, sc: &mut SuperChecker, a: &Type, b: &Type) -> bool {
    if comparison_type(sctx, sc, a, b).is_some() {
        return true;
    }
    match under(b) {
        Type::Primitive(Primitive::None) => true,
        Type::Record(r) => r.iter().any(|f| containable(sctx, sc, a, &f.ty)),
        Type::Array(t) | Type::Set(t) | Type::Option(t) | Type::Error(t) => {
            containable(sctx, sc, a, t.wrapped())
        }
        Type::Map(m) => containable(sctx, sc, a, &m.0) || containable(sctx, sc, a, &m.1),
        Type::Union(u) => u
            .iter()
            .any(|t| *t != Type::NULL && containable(sctx, sc, a, t)),
        _ => false,
    }
}

/// Go's `coerce.InMismatch`.
pub fn in_mismatch(b: &Type) -> String {
    match under(b) {
        Type::Array(_) => "left-hand side of in operator not compatible with array type".into(),
        Type::Set(_) => "left-hand side of in operator not compatible with set type".into(),
        Type::Record(_) => {
            "left-hand side of in operator not compatible with any fields of record on right-hand side".into()
        }
        Type::Map(_) => "left-hand side of in operator not compatible with map value or key type".into(),
        Type::Primitive(Primitive::Net) => {
            "right-hand side of in operator cannot be type net; consider cidr_match()".into()
        }
        b => format!(
            "scalar type mismatch for 'in' operator where right-hand side is not container type: {}",
            superdb::sup::format_type(&b)
        ),
    }
}

/// Go's `coerce.TypeMismatch`.
pub fn type_mismatch(op: &str, a: &Type, b: &Type) -> String {
    format!(
        "type mismatch: {} {op} {}",
        superdb::sup::format_type(a),
        superdb::sup::format_type(b)
    )
}

/// The type a wrapped type (array, set, error, super or option) wraps.
/// (`Arc`'s private `inner` hides the field's own accessor.)
pub trait Wrapped {
    fn wrapped(&self) -> &Type;
}

impl Wrapped for std::sync::Arc<superdb::TypeWrapped> {
    fn wrapped(&self) -> &Type {
        self
    }
}
