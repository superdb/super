//! Functions on super types and fused values (Go's `runtime/expr/function`
//! `upcast.go`, `downcast.go`, `superdefuse.go`, and `TypeOf`,
//! `SuperTypeOf` and `Defuse` in `types.go`).
//!
//! Differences from Go, which are Go bugs: upcasting a named union vector
//! to a record type fails rather than recursing forever, and a bad enum
//! index fails rather than panicking.

// Types are hash keys here as in Go: a type's hash and equality depend
// only on its immutable identity, not on the caches inside it.
#![allow(clippy::mutable_key_type)]
// The to_* methods keep Go's names (toRecord, etc.).
#![allow(clippy::wrong_self_convention)]

use std::collections::HashMap;
use std::sync::Arc;

use superdb_vector::scode::Builder;
use superdb_vector::types::{Type, TypeView, format_type, view};
use superdb_vector::{
    APPLY_NONE, Any, ApplyOpt, Array, Const, Dynamic, Empty, Enum, Error as ErrorVec, Kind, Map,
    Missing, Named, OptionVec, Record, Set, Super, Union, deunion, is_super_all, new_value_builder,
    pick, push_view_or_const, type_value_value, under, value_at,
};

use super::{Function, Spec};
use crate::context::Context;
use crate::expr::defuse::defuse;
use crate::expr::downcast::Downcast as ExprDowncast;
use crate::expr::merge::merge_same_types;
use crate::expr::{Evaluator, SuperDefuse};

/// The function `name` if it's one of this module's.
pub(super) fn lookup(rctx: &Arc<Context>, name: &str) -> Option<Spec> {
    Some(match name {
        "defuse" => Spec::unary(Defuse { rctx: rctx.clone() }),
        "downcast" => Spec::new(Downcast(ExprDowncast::new(rctx)), 2, 2),
        "superdefuse" => Spec::unary(SuperDefuseFn),
        "supertypeof" => Spec::unary(SuperTypeOf { rctx: rctx.clone() }),
        "typeof" => Spec::unary(TypeOf {
            defuse: SuperDefuse::new(rctx),
        }),
        "upcast" => Spec::new(Upcast::new(rctx), 2, 2),
        _ => return None,
    })
}

/// Go's `Upcast`.
pub struct Upcast {
    rctx: Arc<Context>,
    defuse: SuperDefuse,
}

impl Upcast {
    /// Go's `NewUpcast`.
    pub fn new(rctx: &Arc<Context>) -> Upcast {
        Upcast {
            rctx: rctx.clone(),
            defuse: SuperDefuse::new(rctx),
        }
    }

    fn upcast_or_error(&mut self, vec: &Any, typ: &Type) -> Any {
        // Upcasting to any yields super(all) values.
        let typ = self.rctx.sctx.any_to_super(typ);
        match self.upcast(vec, &typ) {
            Some(out) => out,
            None => {
                let msg = format!("upcast: value not a subtype of {}", format_type(&typ));
                ErrorVec::new_wrapped(&self.rctx.sctx, &msg, vec).into()
            }
        }
    }

    /// Go's `Cast`: `vec` upcast to `to`, or `None` if it isn't a subtype.
    pub fn cast(&mut self, vec: &Any, to: &Type) -> Option<Any> {
        let to = self.rctx.sctx.any_to_super(to);
        self.upcast(vec, &to)
    }

    fn upcast(&mut self, vec: &Any, to: &Type) -> Option<Any> {
        superdb_vector::stack::grow(|| self.upcast_here(vec, to))
    }

    fn upcast_here(&mut self, vec: &Any, to: &Type) -> Option<Any> {
        if let Any::Dynamic(d) = vec {
            // Go never passes one here, but a Dynamic's values are upcast
            // one vector at a time.
            let mut vals = Vec::with_capacity(d.values.len());
            for v in &d.values {
                vals.push(self.upcast(v, to)?);
            }
            return Some(Dynamic::new(d.tags.clone(), vals).into());
        }
        if vec.typ() == *to && vec.kind() != Kind::Super {
            return Some(vec.clone());
        }
        if vec.is_empty() {
            return Some(Empty::new(to.clone()).into());
        }
        if to.is_super_all() {
            return Some(self.to_super_all(vec));
        }
        match vec {
            Any::Super(s) => return self.upcast(&s.values, to),
            Any::Const(_)
                if matches!(
                    vec.kind(),
                    Kind::Array | Kind::Set | Kind::Map | Kind::Record
                ) =>
            {
                // Expand a container Const so the cases below see the
                // container itself.
                return self.upcast(&push_view_or_const(vec), to);
            }
            Any::View(v) => {
                let vec2 = self.upcast(&v.any, to)?;
                return Some(pick(&vec2, &v.index));
            }
            _ => {}
        }
        match view(to) {
            TypeView::Record(_) => self.to_record(vec, to),
            TypeView::Array(elem) => {
                let Any::Array(a) = vec else { return None };
                let values = self.deunion_and_upcast(&a.values, elem)?;
                Some(Array::new(to.clone(), a.offsets.clone(), values).into())
            }
            TypeView::Set(elem) => {
                let Any::Set(s) = vec else { return None };
                let values = self.deunion_and_upcast(&s.values, elem)?;
                Some(Set::new(to.clone(), s.offsets.clone(), values).into())
            }
            TypeView::Map(k, v) => {
                let Any::Map(m) = vec else { return None };
                let keys = self.deunion_and_upcast(&m.keys, k)?;
                let values = self.deunion_and_upcast(&m.values, v)?;
                Some(Map::new(to.clone(), m.offsets.clone(), keys, values).into())
            }
            TypeView::Union(types) => self.to_union(vec, to, types),
            TypeView::Enum(syms) => self.to_enum(vec, to, syms),
            TypeView::Error(inner) => {
                let Any::Error(e) = vec else { return None };
                let values = self.upcast(&e.vals, inner)?;
                Some(ErrorVec::new(to.clone(), values).into())
            }
            TypeView::Super(inner) => {
                let subtypes = vec![vec.typ(); vec.len() as usize];
                let values = self.upcast(vec, inner)?;
                Some(Super::new(&self.rctx.sctx, to.clone(), values, &subtypes).into())
            }
            TypeView::Option(inner) => self.to_option(vec, to, inner),
            _ => None,
        }
    }

    fn to_record(&mut self, vec: &Any, to: &Type) -> Option<Any> {
        let Any::Record(rec) = vec else {
            // Go tests the kind, which is a named union's too, and then
            // recurses forever on it.
            if let Any::Union(_) = vec {
                return self.deunion_and_upcast(vec, to);
            }
            return None;
        };
        let from_fields = superdb_vector::types::record_fields(&rec.typ);
        let to_fields = superdb_vector::types::record_fields(to);
        let mut field_vecs = Vec::with_capacity(to_fields.len());
        for f in to_fields {
            let v = match from_fields.iter().position(|ff| ff.name == f.name) {
                Some(n) => rec.fields[n].clone(),
                None => Missing::new(rec.len()).into(),
            };
            field_vecs.push(self.upcast(&v, &f.ty)?);
        }
        Some(Record::new(to.clone(), field_vecs, vec.len()).into())
    }

    fn deunion_and_upcast(&mut self, vec: &Any, to: &Type) -> Option<Any> {
        let deunioned = deunion(vec);
        let Any::Dynamic(d) = &deunioned else {
            return self.upcast(vec, to);
        };
        let mut vecs = Vec::with_capacity(d.values.len());
        for v in &d.values {
            vecs.push(self.upcast(v, to)?);
        }
        // All of vecs have type to so this gives a vector of type to.
        Some(merge_same_types(&Dynamic::new(d.tags.clone(), vecs).into()))
    }

    fn to_union(&mut self, vec: &Any, to: &Type, to_types: &[Type]) -> Option<Any> {
        let Any::Union(u) = vec else {
            let values = self.to_union_value(vec, to_types)?;
            return Some(Union::new_of_one(to.clone(), values).into());
        };
        let mut types: Vec<Type> = Vec::new();
        let mut values = Vec::with_capacity(to_types.len());
        for v in u.values() {
            let v = self.to_union_value(v, to_types)?;
            let typ = v.typ();
            if !types.contains(&typ) {
                types.push(typ);
            }
            values.push(v);
        }
        let mut tags = u.tags().to_vec();
        let merged = merge_same_types(&Dynamic::new(tags.clone(), values).into());
        match merged {
            Any::Dynamic(d) => {
                tags = d.tags.clone();
                values = d.values.clone();
            }
            merged => {
                tags = vec![0; merged.len() as usize];
                values = vec![merged];
            }
        }
        for typ in to_types {
            if !types.contains(typ) {
                values.push(Empty::new(typ.clone()).into());
            }
        }
        Some(Union::new(to.clone(), tags, values).into())
    }

    fn to_union_value(&mut self, vec: &Any, to_types: &[Type]) -> Option<Any> {
        let tag = upcast_union_tag(to_types, &vec.typ())?;
        self.upcast(vec, &to_types[tag])
    }

    fn to_enum(&mut self, vec: &Any, to: &Type, to_syms: &[String]) -> Option<Any> {
        let Any::Enum(e) = vec else { return None };
        let TypeView::Enum(from_syms) = view(&e.typ) else {
            return None;
        };
        let mut indexes = Vec::with_capacity(vec.len() as usize);
        for &from in &e.uint.values {
            let symbol = usize::try_from(from).ok().and_then(|k| from_syms.get(k))?;
            let k = to_syms.iter().position(|s| s == symbol)?;
            indexes.push(k as u64);
        }
        Some(Enum::new(to.clone(), indexes).into())
    }

    /// Go's `toSuperAll`: the `super(all)` values of `vec`, whose values are
    /// the encoded values of their subtypes.  A super value in `vec` is
    /// defused first so its subtype is its original type rather than its
    /// fused type.
    fn to_super_all(&mut self, vec: &Any) -> Any {
        if is_super_all(vec) {
            return vec.clone();
        }
        let vec = self.defuse.eval(vec);
        let n = vec.len();
        let mut subtypes = Vec::with_capacity(n as usize);
        let mut b = new_value_builder(&Type::ALL);
        let mut sb = Builder::new();
        for i in 0..n {
            let (typ, body) = value_at(&mut sb, &vec, i);
            subtypes.push(typ);
            b.write(body);
        }
        let sctx = &self.rctx.sctx;
        Super::new(sctx, sctx.super_all(), b.build(sctx), &subtypes).into()
    }

    fn to_option(&mut self, vec: &Any, to: &Type, inner: &Type) -> Option<Any> {
        match under(vec) {
            Any::Option(o) => {
                return o.apply(|tags, some, none| {
                    let Some(some) = some else {
                        return Some(OptionVec::new_none(to.clone(), none?.len()).into());
                    };
                    let some = self.upcast(some, inner)?;
                    match none {
                        None => Some(OptionVec::new_some(to.clone(), some).into()),
                        Some(none) => {
                            Some(OptionVec::new(to.clone(), tags.to_vec(), some, none).into())
                        }
                    }
                });
            }
            Any::Missing(_) => return Some(OptionVec::new_none(to.clone(), vec.len()).into()),
            Any::View(v) => {
                // Push the view under any names, keeping the names.  (Go
                // pushes vec, which for a view of a named value returns
                // the view, and so recurses until the stack overflows: see
                // port/DIVERGENCES.md, "upcast: a view of named values
                // to an option type recurses forever".)
                let pushed = push_view_or_const(under(vec));
                if !matches!(pushed, Any::View(_)) {
                    return self.to_option(&with_names(vec, pushed), to, inner);
                }
                let out = self.to_option(&with_names(vec, v.any.clone()), to, inner)?;
                return Some(pick(&out, &v.index));
            }
            _ => {}
        }
        let vec = self.upcast(vec, inner)?;
        Some(OptionVec::new_some(to.clone(), vec).into())
    }
}

/// `inner` wrapped in the named types around the vector under `vec`'s
/// names (see [`under`]), outermost first.
fn with_names(vec: &Any, inner: Any) -> Any {
    match vec {
        Any::Named(n) => Named::new(n.typ.clone(), with_names(&n.any, inner)).into(),
        _ => inner,
    }
}

impl Function for Upcast {
    fn call(&mut self, args: &[Any]) -> Any {
        let (from, to) = (&args[0], &args[1]);
        if to.kind() != Kind::Type {
            return ErrorVec::new_wrapped(&self.rctx.sctx, "upcast: type argument not a type", to)
                .into();
        }
        if let Any::Const(_) = to {
            return self.upcast_or_error(from, &type_value_value(to, 0));
        }
        let mut distinct: Vec<Type> = Vec::new();
        let mut type_to_tag: HashMap<Type, u32> = HashMap::new();
        let mut indexes: Vec<Vec<u32>> = Vec::new();
        let mut tags = Vec::with_capacity(to.len() as usize);
        for i in 0..to.len() {
            let typ = type_value_value(to, i);
            let tag = *type_to_tag.entry(typ.clone()).or_insert_with(|| {
                distinct.push(typ);
                indexes.push(Vec::new());
                distinct.len() as u32 - 1
            });
            indexes[tag as usize].push(i);
            tags.push(tag);
        }
        if distinct.len() <= 1 {
            let Some(typ) = distinct.first() else {
                return from.clone();
            };
            return self.upcast_or_error(from, typ);
        }
        let vecs = distinct
            .iter()
            .zip(&indexes)
            .map(|(typ, index)| self.upcast_or_error(&pick(from, index), typ))
            .collect();
        Dynamic::new(tags, vecs).into()
    }
}

/// Go's `samfunc.UpcastUnionTag`: the tag in union types `types` of a value
/// of type `out` upcast to the union.
pub fn upcast_union_tag(types: &[Type], out: &Type) -> Option<usize> {
    if let Some(k) = types
        .iter()
        .position(|t| matches!(view(t), TypeView::Option(inner) if inner == out))
    {
        return Some(k);
    }
    match view(out) {
        // A named or ref type matches only itself.
        TypeView::Named(..) | TypeView::Ref(..) => return types.iter().position(|t| t == out),
        _ => {}
    }
    let plain = |t: &Type| !matches!(view(t), TypeView::Named(..) | TypeView::Ref(..));
    if out.kind() == superdb::Kind::Primitive {
        let id = out.id();
        return types.iter().position(|t| plain(t) && t.id() == id);
    }
    let k = out.kind();
    types.iter().position(|t| plain(t) && t.kind() == k)
}

/// Go's `downcast` function.
pub struct Downcast(ExprDowncast);

impl Function for Downcast {
    fn call(&mut self, args: &[Any]) -> Any {
        self.0.to(&args[0], &args[1])
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }
}

/// Go's `superDefuse`: its argument, which [`Call`](crate::expr::call::Call)
/// has defused.
pub struct SuperDefuseFn;

impl Function for SuperDefuseFn {
    fn call(&mut self, args: &[Any]) -> Any {
        args[0].clone()
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }
}

/// Go's `Defuse`: removes unions from values.
pub struct Defuse {
    rctx: Arc<Context>,
}

impl Function for Defuse {
    fn call(&mut self, args: &[Any]) -> Any {
        defuse(&self.rctx.sctx, &args[0])
    }
}

/// Go's `TypeOf`.
pub struct TypeOf {
    defuse: SuperDefuse,
}

impl Function for TypeOf {
    fn call(&mut self, args: &[Any]) -> Any {
        self.defuse.types(&args[0])
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }

    /// The type of a super value is computed from its subtypes without its
    /// data (which might not be loaded; see the optimizer's demand
    /// analysis).
    fn no_defuse(&self) -> bool {
        true
    }
}

/// Go's `SuperTypeOf`: typeof without superdefusing its argument, so the
/// type of a value with super types (e.g., from superfuse) includes the
/// super types.
pub struct SuperTypeOf {
    rctx: Arc<Context>,
}

impl Function for SuperTypeOf {
    fn call(&mut self, args: &[Any]) -> Any {
        Const::new_type(&self.rctx.sctx, &args[0].typ(), args[0].len()).into()
    }

    fn apply_opt(&self) -> ApplyOpt {
        APPLY_NONE
    }

    fn no_defuse(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use superdb_vector::{Const, Dict, View};

    use super::*;
    use crate::expr::call::Call;
    use crate::expr::merge::tests::{sups, types, vec_of};
    use crate::expr::{BoxEval, EvalFn};

    /// Calls the function `name` as a query would on the vectors `args`
    /// and returns each result value and its type.
    fn call(rctx: &Arc<Context>, name: &str, args: Vec<Any>) -> Vec<String> {
        let func = super::super::new(rctx, name, args.len()).unwrap();
        let exprs = args
            .into_iter()
            .map(|a| Box::new(EvalFn(move |_: &Any| a.clone())) as BoxEval)
            .collect();
        let mut call = Call::new(rctx, func, exprs);
        let out = call.eval(&superdb_vector::Null::new(1).into());
        sups(&out)
            .into_iter()
            .zip(types(&out))
            .map(|(v, t)| format!("{v} {t}"))
            .collect()
    }

    fn rctx() -> Arc<Context> {
        Context::new(superdb::Context::new())
    }

    const SUPERS: &[&str] = &[
        "super(1::(int64|string),<int64>)",
        "super(\"a\"::(int64|string),<string>)",
        "super(2::(int64|string),<int64>)",
    ];

    #[test]
    fn typeof_super_forms() {
        let rctx = rctx();
        let sctx = &rctx.sctx;
        let vec = vec_of(sctx, SUPERS);
        assert_eq!(
            call(&rctx, "typeof", vec![vec.clone()]),
            ["<int64> type", "<string> type", "<int64> type"]
        );
        let view: Any = View::new(vec.clone(), vec![1, 1]).into();
        assert_eq!(
            call(&rctx, "typeof", vec![view.clone()]),
            ["<string> type", "<string> type"]
        );
        assert_eq!(
            call(&rctx, "superdefuse", vec![view]),
            ["\"a\" string", "\"a\" string"]
        );
        let one = vec_of(sctx, &SUPERS[..1]);
        let c: Any = Const::new(one, 2).into();
        assert_eq!(
            call(&rctx, "typeof", vec![c.clone()]),
            ["<int64> type", "<int64> type"]
        );
        assert_eq!(
            call(&rctx, "supertypeof", vec![c.clone()]),
            ["<super(int64|string)> type", "<super(int64|string)> type"]
        );
        assert_eq!(call(&rctx, "superdefuse", vec![c]), ["1 int64", "1 int64"]);
        // No values.
        let empty: Any = Empty::new(vec.typ()).into();
        assert!(call(&rctx, "typeof", vec![empty.clone()]).is_empty());
        assert!(call(&rctx, "superdefuse", vec![empty]).is_empty());
    }

    #[test]
    fn superdefuse_containers_and_errors() {
        let rctx = rctx();
        let vec = vec_of(
            &rctx.sctx,
            &[
                "[super(1::(int64|string),<int64>),super(\"a\"::(int64|string),<string>)]",
                "[]::[super(int64|string)]",
                "error(super(1::(int64|string),<int64>))",
                "null",
                "{a:super(1::(int64|string),<int64>),b:missing::(int64|missing)}",
            ],
        );
        assert_eq!(
            call(&rctx, "superdefuse", vec![vec.clone()]),
            [
                "[1,\"a\"] [int64|string]",
                "[] [none]",
                "error(1) error(int64)",
                "null null",
                "{a:1,b:missing::(int64|missing)} {a:int64,b:int64|missing}",
            ]
        );
        assert_eq!(
            call(&rctx, "typeof", vec![vec]),
            [
                "<[int64|string]> type",
                "<[none]> type",
                "<error(int64)> type",
                "<null> type",
                "<{a:int64,b:int64|missing}> type",
            ]
        );
    }

    #[test]
    fn downcast_type_args() {
        let rctx = rctx();
        let sctx = &rctx.sctx;
        let from = vec_of(sctx, &["1::(int64|string)", "\"a\"::(int64|string)", "2"]);
        // A vector of types, one per value.
        let to = vec_of(sctx, &["<int64>", "<int64|string>", "<string>"]);
        assert_eq!(
            call(&rctx, "downcast", vec![from.clone(), to]),
            [
                "1 int64",
                "\"a\"::(int64|string) int64|string",
                "error({message:\"downcast: type mismatch to string\",on:2}) \
                 error({message:string,on:int64})",
            ]
        );
        // A constant type.
        let to: Any = Const::new(vec_of(sctx, &["<int64>"]), 3).into();
        assert_eq!(
            call(&rctx, "downcast", vec![from.clone(), to])[..1],
            ["1 int64"]
        );
        // A dictionary of types.
        let types = vec_of(sctx, &["<string>", "<int64>"]);
        let to: Any = Dict::new(types, vec![1, 0, 1], vec![1, 2]).into();
        assert_eq!(
            call(&rctx, "downcast", vec![from.clone(), to])[..2],
            ["1 int64", "\"a\" string"]
        );
        // Not a type.
        let to = vec_of(sctx, &["1", "2", "3"]);
        assert_eq!(
            call(&rctx, "downcast", vec![from, to])[0],
            "error({message:\"downcast: type argument not a type\",on:1}) \
             error({message:string,on:int64})"
        );
    }

    #[test]
    fn downcast_lists_with_errors() {
        let rctx = rctx();
        let sctx = &rctx.sctx;
        let from = vec_of(
            sctx,
            &[
                "[1::(int64|string),2::(int64|string)]",
                "[]::[int64|string]",
                "[\"a\"::(int64|string),3::(int64|string)]",
            ],
        );
        let to: Any = Const::new(vec_of(sctx, &["<[int64]>"]), 3).into();
        let out = call(&rctx, "downcast", vec![from, to.clone()]);
        assert_eq!(out[0], "[1,2] [int64]");
        assert_eq!(out[1], "[]::[int64] [int64]");
        assert!(
            out[2].starts_with("error({message:\"downcast: type mismatch to int64\",on:\"a\"})")
        );
        // Every element fails: an error per list, not per element.
        let from = vec_of(
            sctx,
            &[
                "[\"a\"::(int64|string),\"b\"::(int64|string)]",
                "[]::[int64|string]",
            ],
        );
        let to: Any = Const::new(vec_of(sctx, &["<[int64]>"]), 2).into();
        let out = call(&rctx, "downcast", vec![from, to]);
        assert_eq!(out.len(), 2);
        assert!(
            out[0].starts_with("error({message:\"downcast: type mismatch to int64\",on:\"a\"})")
        );
        assert_eq!(out[1], "[]::[int64] [int64]");
    }

    #[test]
    fn upcast_type_args() {
        let rctx = rctx();
        let sctx = &rctx.sctx;
        let from = vec_of(sctx, &["1", "\"a\"", "true"]);
        let to = vec_of(
            sctx,
            &["<int64|string>", "<int64|string>", "<int64|string>"],
        );
        assert_eq!(
            call(&rctx, "upcast", vec![from.clone(), to]),
            [
                "1::(int64|string) int64|string",
                "\"a\"::(int64|string) int64|string",
                "error({message:\"upcast: value not a subtype of int64|string\",on:true}) \
                 error({message:string,on:bool})",
            ]
        );
        let to = vec_of(sctx, &["<int64>", "<super(int64|string)>", "<any>"]);
        assert_eq!(
            call(&rctx, "upcast", vec![from.clone(), to]),
            ["1 int64", "\"a\" super(int64|string)", "true super(all)",]
        );
        let to = vec_of(sctx, &["1", "2", "3"]);
        assert_eq!(
            call(&rctx, "upcast", vec![from, to])[0],
            "error({message:\"upcast: type argument not a type\",on:1}) \
             error({message:string,on:int64})"
        );
    }

    #[test]
    fn defuse_forms() {
        let rctx = rctx();
        let sctx = &rctx.sctx;
        let one = vec_of(sctx, &["{a:1::(int64|string)}"]);
        let c: Any = Const::new(one, 2).into();
        assert_eq!(
            call(&rctx, "defuse", vec![c]),
            ["{a:1} {a:int64}", "{a:1} {a:int64}"]
        );
        let vec = vec_of(sctx, &["[1::(int64|string)]", "[\"a\"::(int64|string)]"]);
        let view: Any = View::new(vec, vec![1]).into();
        assert_eq!(call(&rctx, "defuse", vec![view]), ["[\"a\"] [string]"]);
        let vec = vec_of(sctx, &["null", "error(1::(int64|string))"]);
        assert_eq!(
            call(&rctx, "defuse", vec![vec]),
            ["null null", "error(1::(int64|string)) error(int64|string)"]
        );
    }

    #[test]
    fn upcast_union_tags() {
        let sctx = superdb::Context::new();
        let t = |s: &str| superdb::sup::parse_type(&sctx, s).unwrap();
        let types = [t("int64"), t("option(string)"), t("{a:int64}")];
        assert_eq!(upcast_union_tag(&types, &t("int64")), Some(0));
        assert_eq!(upcast_union_tag(&types, &t("string")), Some(1));
        assert_eq!(upcast_union_tag(&types, &t("{b:int64}")), Some(2));
        assert_eq!(upcast_union_tag(&types, &t("bool")), None);
        let versions: Vec<_> = ["int64", "string"]
            .iter()
            .map(|s| sctx.lookup_type_scoped("acme.com/x", "User", &t(s)))
            .collect::<superdb::Result<_>>()
            .unwrap();
        assert_eq!(upcast_union_tag(&versions, &versions[0]), Some(0));
        assert_eq!(upcast_union_tag(&versions, &versions[1]), Some(1));
        assert_eq!(upcast_union_tag(&versions[..1], &versions[1]), None);
    }
}
