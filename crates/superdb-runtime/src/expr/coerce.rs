//! The comparison types of SuperDB's comparison operators (the parts of
//! Go's `runtime/sam/expr/coerce` that `Compare` uses: `compare.go`,
//! `promote.go` and `overflow.go`).

use superdb_vector::types::{Primitive, Type, TypeView, view};

/// Go's `super.IsInteger`: an unsigned or signed integer type ID.
pub fn is_integer(id: u32) -> bool {
    id <= Primitive::Int128.id()
}

/// Go's `super.IsNumber`: an integer, duration, time or float type ID.
pub fn is_number(id: u32) -> bool {
    id <= Primitive::Float64.id()
}

/// Go's `super.IsFloat`.
pub fn is_float(id: u32) -> bool {
    (Primitive::Float16.id()..=Primitive::Float64.id()).contains(&id)
}

/// Go's `super.IsSigned`: a signed integer, duration or time type ID.
pub fn is_signed(id: u32) -> bool {
    (Primitive::Int8.id()..=Primitive::Time.id()).contains(&id)
}

/// Go's `super.IsUnsigned`.
pub fn is_unsigned(id: u32) -> bool {
    id <= Primitive::Uint128.id()
}

/// Go's `isNumeric`: an integer or float type ID.  Unlike
/// [`is_number`], it excludes duration and time types, which are
/// comparable only with themselves.
fn is_numeric(id: u32) -> bool {
    is_integer(id) || is_float(id)
}

/// Go's `IntBits`, for the signed integer types up to 64 bits.
pub fn int_bits(typ: &Type) -> Option<u32> {
    match typ.id() {
        id if id == Primitive::Int8.id() => Some(8),
        id if id == Primitive::Int16.id() => Some(16),
        id if id == Primitive::Int32.id() => Some(32),
        id if id == Primitive::Int64.id()
            || id == Primitive::Duration.id()
            || id == Primitive::Timestamp.id() =>
        {
            Some(64)
        }
        _ => None,
    }
}

/// Go's `UintBits`.
pub fn uint_bits(typ: &Type) -> Option<u32> {
    match typ.id() {
        id if id == Primitive::Uint8.id() => Some(8),
        id if id == Primitive::Uint16.id() => Some(16),
        id if id == Primitive::Uint32.id() => Some(32),
        id if id == Primitive::Uint64.id() => Some(64),
        _ => None,
    }
}

/// Go's `TypeMismatch`.
pub fn type_mismatch(op: &str, a: &Type, b: &Type) -> String {
    format!(
        "type mismatch: {} {} {}",
        superdb::sup::format_type(a),
        op,
        superdb::sup::format_type(b)
    )
}

/// Go's `ErrIncompatibleTypes`.
pub const ERR_INCOMPATIBLE_TYPES: &str = "incompatible types";

/// Go's `CompareFloats`: like `cmp.Compare` but with NaN after all other
/// values (as Postgres does).
pub fn compare_floats(a: f64, b: f64) -> std::cmp::Ordering {
    match (a.is_nan(), b.is_nan()) {
        (false, false) => a.partial_cmp(&b).expect("not NaN"),
        (an, bn) => an.cmp(&bn),
    }
}

/// Go's `IsUnknown`: any or super(all), the type of a value whose type
/// isn't known.
pub fn is_unknown(typ: &Type) -> bool {
    *typ == Type::ANY || is_super_all(typ)
}

/// Go's `super.IsSuperAll`.
pub fn is_super_all(typ: &Type) -> bool {
    matches!(view(typ.under()), TypeView::Super(t) if *t == Type::ALL)
}

fn is_super(typ: &Type) -> bool {
    matches!(view(typ.under()), TypeView::Super(_))
}

/// Go's `coerce.Under`: `typ` without its names and super types.
pub fn under(typ: &Type) -> Type {
    let mut typ = typ.under();
    while let TypeView::Super(t) = view(typ) {
        if *t == Type::ALL {
            return Type::ANY;
        }
        typ = t.under();
    }
    typ.clone()
}

/// Go's `ComparisonType`: the type to which values of types `a` and `b`
/// are coerced by a comparison operator, or `None` if they can't be
/// compared.  `has_super` reports whether a type contains a super type.
pub fn comparison_type(
    sctx: &superdb::Context,
    has_super: &mut dyn FnMut(&Type) -> bool,
    a: &Type,
    b: &Type,
) -> Option<Type> {
    stacker::maybe_grow(128 * 1024, 2 * 1024 * 1024, || {
        comparison_type_inner(sctx, has_super, a, b)
    })
}

fn comparison_type_inner(
    sctx: &superdb::Context,
    has_super: &mut dyn FnMut(&Type) -> bool,
    a: &Type,
    b: &Type,
) -> Option<Type> {
    if a == b && !has_super(a) {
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
        for ta in fused_types(&a, a_fused) {
            for tb in fused_types(&b, b_fused) {
                comparison_type(sctx, has_super, &ta, &tb)?;
            }
        }
        return Some(Type::ANY);
    }
    if a == b && !has_super(&a) {
        return Some(a);
    }
    // Type none has no values (e.g., it's the element type of an empty
    // array), so it compares with any type.
    if a == Type::NONE {
        return Some(b);
    }
    if b == Type::NONE {
        return Some(a);
    }
    let (a, a_null) = without_null(sctx, &a);
    let (b, b_null) = without_null(sctx, &b);
    if a_null || b_null {
        let (a, b) = match (a, b) {
            (None, None) => return Some(Type::NULL),
            (None, Some(b)) => (b.clone(), b),
            (Some(a), None) => (a.clone(), a),
            (Some(a), Some(b)) => (a, b),
        };
        let typ = comparison_type(sctx, has_super, &a, &b)?;
        if is_unknown(&typ) {
            return Some(typ);
        }
        return Some(sctx.nullable(&typ));
    }
    let (a, b) = (a.expect("not null"), b.expect("not null"));
    let (aid, bid) = (a.id(), b.id());
    if is_numeric(aid) && is_numeric(bid) {
        return Primitive::from_id(promote(aid, bid)).map(Type::Primitive);
    }
    if matches!(view(&a), TypeView::Union(_)) || matches!(view(&b), TypeView::Union(_)) {
        return union_comparison_type(sctx, has_super, &a, &b);
    }
    match (view(&a), view(&b)) {
        (TypeView::Record(af), TypeView::Record(bf)) => {
            if af.len() != bf.len() {
                return None;
            }
            let mut unknown = false;
            let mut fields = Vec::with_capacity(af.len());
            for (fa, fb) in af.iter().zip(bf) {
                if fa.name != fb.name {
                    return None;
                }
                let typ = comparison_type(sctx, has_super, &fa.ty, &fb.ty)?;
                unknown = unknown || is_unknown(&typ);
                fields.push(superdb::Field::new(&fa.name, typ));
            }
            if unknown {
                return Some(Type::ANY);
            }
            sctx.lookup_type_record(fields).ok()
        }
        (TypeView::Array(ae), TypeView::Array(be)) => {
            let typ = comparison_type(sctx, has_super, ae, be)?;
            if is_unknown(&typ) {
                return Some(typ);
            }
            Some(sctx.lookup_type_array(&typ))
        }
        (TypeView::Set(ae), TypeView::Set(be)) => {
            let typ = comparison_type(sctx, has_super, ae, be)?;
            if is_unknown(&typ) {
                return Some(typ);
            }
            Some(sctx.lookup_type_set(&typ))
        }
        (TypeView::Map(ak, av), TypeView::Map(bk, bv)) => {
            let key = comparison_type(sctx, has_super, ak, bk)?;
            let val = comparison_type(sctx, has_super, av, bv)?;
            if is_unknown(&key) || is_unknown(&val) {
                return Some(Type::ANY);
            }
            Some(sctx.lookup_type_map(&key, &val))
        }
        (TypeView::Option(ae), TypeView::Option(be)) => {
            let typ = comparison_type(sctx, has_super, ae, be)?;
            if is_unknown(&typ) {
                return Some(typ);
            }
            Some(sctx.lookup_type_option(&typ))
        }
        _ => None,
    }
}

/// Go's `Promote` for the types of two numbers, `aid` and `bid`, which
/// are integer or float type IDs.  Go's `Promote` also checks whether an
/// unsigned value fits a signed type, but `ComparisonType` calls it
/// without values, so that check never fails there.
pub(crate) fn promote(mut aid: u32, mut bid: u32) -> u32 {
    if aid == bid {
        return aid;
    }
    if is_float(aid) {
        if !is_float(bid) {
            bid = promote_float(bid);
        }
    } else if is_float(bid) {
        aid = promote_float(aid);
    } else if is_signed(aid) {
        if is_unsigned(bid) {
            bid = promote_int(bid);
        }
    } else if is_signed(bid) && is_unsigned(aid) {
        aid = promote_int(aid);
    }
    aid.max(bid)
}

/// Go's `promoteFloat`.
fn promote_float(id: u32) -> u32 {
    use Primitive::*;
    if [Uint8, Uint16, Int8, Int16].iter().any(|p| p.id() == id) {
        Float16.id()
    } else if [Uint32, Int32].iter().any(|p| p.id() == id) {
        Float32.id()
    } else {
        Float64.id()
    }
}

/// Go's `promoteInt`.
fn promote_int(id: u32) -> u32 {
    use Primitive::*;
    match Primitive::from_id(id) {
        Some(Uint8) => Int8.id(),
        Some(Uint16) => Int16.id(),
        Some(Uint32) => Int32.id(),
        Some(Uint64) => Int64.id(),
        Some(Uint128) => Int128.id(),
        _ => id,
    }
}

/// Go's `unionComparisonType`.
fn union_comparison_type(
    sctx: &superdb::Context,
    has_super: &mut dyn FnMut(&Type) -> bool,
    a: &Type,
    b: &Type,
) -> Option<Type> {
    let a_types = union_types(a);
    let mut types = a_types.clone();
    let mut shared = false;
    'next: for tb in union_types(b) {
        for ta in &a_types {
            let Some(typ) = comparison_type(sctx, has_super, ta, &tb) else {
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

fn union_types(typ: &Type) -> Vec<Type> {
    match view(typ) {
        TypeView::Union(types) => types.to_vec(),
        _ => vec![typ.clone()],
    }
}

/// Go's `fusedTypes`.
fn fused_types(typ: &Type, fused: bool) -> Vec<Type> {
    if fused {
        union_types(typ)
    } else {
        vec![typ.clone()]
    }
}

/// Go's `withoutNull`: `typ` without null and whether `typ` is null or a
/// union with null.  The type is `None` if `typ` is null.
fn without_null(sctx: &superdb::Context, typ: &Type) -> (Option<Type>, bool) {
    if *typ == Type::NULL {
        return (None, true);
    }
    let TypeView::Union(members) = view(typ) else {
        return (Some(typ.clone()), false);
    };
    let Some(tag) = members.iter().position(|t| *t == Type::NULL) else {
        return (Some(typ.clone()), false);
    };
    let types: Vec<Type> = members
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != tag)
        .map(|(_, t)| t.clone())
        .collect();
    if types.len() == 1 {
        return (Some(types[0].clone()), true);
    }
    (Some(sctx.must_lookup_type_union(&types)), true)
}

/// Go's `Containable`: whether a value of type `a` can be compared with a
/// value of type `b` or with some value nested in it, as the in operator
/// requires.  A null in a union doesn't count since that would make
/// anything containable in a nullable type.  (The caller handles a
/// top-level union by checking each of its types.)
pub fn containable(
    sctx: &superdb::Context,
    has_super: &mut dyn FnMut(&Type) -> bool,
    a: &Type,
    b: &Type,
) -> bool {
    stacker::maybe_grow(128 * 1024, 2 * 1024 * 1024, || {
        if comparison_type(sctx, has_super, a, b).is_some() {
            return true;
        }
        let b = under(b);
        if b == Type::NONE {
            return true;
        }
        match view(&b) {
            TypeView::Record(fields) => fields
                .iter()
                .any(|f| containable(sctx, has_super, a, &f.ty)),
            TypeView::Array(t) | TypeView::Set(t) | TypeView::Option(t) | TypeView::Error(t) => {
                containable(sctx, has_super, a, t)
            }
            TypeView::Map(k, v) => {
                containable(sctx, has_super, a, k) || containable(sctx, has_super, a, v)
            }
            TypeView::Union(types) => types
                .iter()
                .any(|t| *t != Type::NULL && containable(sctx, has_super, a, t)),
            _ => false,
        }
    })
}

/// Go's `InMismatch`: the message of the error for the in operator when
/// its left-hand side isn't containable in a right-hand side of type `b`.
pub fn in_mismatch(b: &Type) -> String {
    let b = under(b);
    match view(&b) {
        TypeView::Array(_) => "left-hand side of in operator not compatible with array type".into(),
        TypeView::Set(_) => "left-hand side of in operator not compatible with set type".into(),
        TypeView::Record(_) => "left-hand side of in operator not compatible with any fields of record on right-hand side".into(),
        TypeView::Map(..) => {
            "left-hand side of in operator not compatible with map value or key type".into()
        }
        TypeView::Primitive(Primitive::Net) => {
            "right-hand side of in operator cannot be type net; consider cidr_match()".into()
        }
        _ => format!(
            "scalar type mismatch for 'in' operator where right-hand side is not container type: {}",
            superdb::sup::format_type(&b)
        ),
    }
}
