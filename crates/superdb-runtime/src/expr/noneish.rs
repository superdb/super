//! The coalesce operator `??` (Go's `runtime/expr/noneish.go`).

use superdb_vector::scode::{self, Builder};
use superdb_vector::types::{Type, TypeView, view};
use superdb_vector::{
    APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Kind, add_no_rip, combine, pick, under, under_option,
    value_at,
};

use super::{BoxEval, Evaluator, apply_all};

/// `lhs ?? rhs` (Go's `Noneish`): `rhs` where `lhs` is null or none, the
/// value of an option `lhs` where it's some, and `lhs` elsewhere.
pub struct Noneish {
    lhs: BoxEval,
    rhs: BoxEval,
}

impl Noneish {
    /// Go's `NewNoneish`.
    pub fn new(lhs: BoxEval, rhs: BoxEval) -> Noneish {
        Noneish { lhs, rhs }
    }
}

impl Evaluator for Noneish {
    fn eval(&mut self, this: &Any) -> Any {
        let lhs = self.lhs.eval(this);
        let rhs = self.rhs.eval(this);
        apply(lhs, rhs)
    }
}

/// Go's `apply`: evaluates `lhs ?? rhs`, ripping `lhs`'s anonymous unions
/// (and super values) into their members but not its named unions (see
/// [`eval_named_union`]), which [`APPLY_RIP_UNIONS`] would rip too.
fn apply(lhs: Any, rhs: Any) -> Any {
    let rhs = add_no_rip(Some(&rhs)).expect("a vector");
    apply_all(
        APPLY_RIP_SUPERS,
        |vecs| {
            let (lhs, rhs) = (&vecs[0], &vecs[1]);
            if is_named_union(&lhs.typ()) {
                return eval_named_union(lhs, rhs);
            }
            if let Any::Union(u) = under(lhs) {
                return apply(Any::Dynamic(u.dynamic().clone()), rhs.clone());
            }
            eval(lhs, rhs)
        },
        vec![lhs, rhs],
    )
}

/// Go's `eval`.
fn eval(lhs: &Any, rhs: &Any) -> Any {
    match under(lhs).kind() {
        Kind::Null | Kind::None => rhs.clone(),
        Kind::Option => under_option(lhs).coalesce(rhs),
        _ => lhs.clone(),
    }
}

/// Go's `evalNamedUnion`: evaluates `lhs ?? rhs` where `lhs` has a named
/// union type.  As for an anonymous union, a null, none, or option member
/// of the union is replaced (or, for an option some, unwrapped) as above,
/// but the other values of `lhs` are returned with their named type
/// (rather than the types of their union members as when the union is
/// ripped).
fn eval_named_union(lhs: &Any, rhs: &Any) -> Any {
    let (keep, change) = noneish_slots(lhs);
    if change.is_empty() {
        return lhs.clone();
    }
    let changed = apply_all(
        APPLY_RIP_UNIONS | APPLY_RIP_SUPERS,
        |vecs| eval(&vecs[0], &vecs[1]),
        vec![
            pick(lhs, &change),
            add_no_rip(Some(&pick(rhs, &change))).expect("a vector"),
        ],
    );
    if keep.is_empty() {
        return changed;
    }
    combine(&pick(lhs, &keep), &change, changed)
}

/// Go's `noneishSlots`: the slots of `lhs`, a vector of a named union
/// type, whose values `??` returns as is and the slots of the others,
/// i.e., the values of null, none, and option members of the union.
fn noneish_slots(lhs: &Any) -> (Vec<u32>, Vec<u32>) {
    let (mut keep, mut change) = (Vec::new(), Vec::new());
    if let Any::Union(u) = under(lhs) {
        // Whether a value is returned as is depends only on its member.
        let is_noneish: Vec<bool> = u
            .values()
            .iter()
            .map(|m| is_noneish_type(&m.typ()))
            .collect();
        for (slot, &tag) in u.tags().iter().enumerate() {
            if is_noneish[tag as usize] {
                change.push(slot as u32);
            } else {
                keep.push(slot as u32);
            }
        }
        return (keep, change);
    }
    let mut b = Builder::new();
    for slot in 0..lhs.len() {
        let (typ, body) = value_at(&mut b, lhs, slot);
        if is_noneish_type(&deunion_into_nameds(typ, body)) {
            change.push(slot);
        } else {
            keep.push(slot);
        }
    }
    (keep, change)
}

/// The type of the value of type `typ` and body `body` with its unions
/// taken off, as Go's `DeunionIntoNameds` gives it: a union under one
/// name is taken off too.
fn deunion_into_nameds(mut typ: Type, body: &[u8]) -> Type {
    let mut body = body.to_vec();
    loop {
        let t = match &typ {
            Type::Named(n) => n.inner().clone(),
            t => t.clone(),
        };
        let TypeView::Union(types) = view(&t) else {
            return typ;
        };
        let (tag, inner) = scode::untag(&body);
        let Some(member) = types.get(tag) else {
            return typ;
        };
        typ = member.clone();
        body = inner.to_vec();
    }
}

/// Go's `isNoneishType`.
fn is_noneish_type(typ: &Type) -> bool {
    matches!(view(typ.under()), TypeView::Option(_))
        || *typ.under() == Type::NULL
        || *typ.under() == Type::NONE
}

/// Go's `isNamedUnion`.
fn is_named_union(typ: &Type) -> bool {
    matches!(typ, Type::Named(_)) && matches!(view(typ.under()), TypeView::Union(_))
}
