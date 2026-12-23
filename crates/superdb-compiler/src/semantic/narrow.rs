//! Narrowing types by predicates.
//!
//! Go: `compiler/semantic/narrow.go`.  See Go's comment on `narrow` for the
//! forms of predicates that narrow.

use superdb::{Field, Kind, Primitive, Type, Value};
use superdb_dag::Chain;

use super::Translator;
use super::checker::{
    defuse, flatten, has_missing, has_unknown, is_error_type, is_missing_type, is_noneish_type,
};
use super::coerce::Wrapped;
use super::coerce::under as cu;
use super::sem::{self, Expr};

/// A refiner returns the type of the values of typ that may satisfy a
/// predicate and None if none do.
type Refiner<'a> = dyn Fn(&mut Translator, &Type) -> Option<Type> + 'a;

fn is_present(typ: &Type) -> bool {
    !is_error_type(typ) && !is_missing_type(typ) && !is_noneish_type(typ)
}

fn is_error_like(typ: &Type) -> bool {
    is_error_type(typ) || is_missing_type(typ)
}

fn not_error_like(typ: &Type) -> bool {
    !is_error_like(typ)
}

fn is_comparable(typ: &Type) -> bool {
    !is_error_type(typ) && !is_missing_type(typ) && cu(typ) != Type::NULL
}

fn index_of_field(fields: &[Field], name: &str) -> Option<usize> {
    fields.iter().position(|f| f.name == name)
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Primitive => "primitive",
        Kind::Record => "record",
        Kind::Array => "array",
        Kind::Set => "set",
        Kind::Map => "map",
        Kind::Union => "union",
        Kind::Enum => "enum",
        Kind::Decimal => "decimal",
        Kind::Super => "super",
        Kind::Option => "option",
        Kind::Error => "error",
    }
}

/// hasKind returns true if a value of type typ (but not a union type) may
/// have the kind kind according to the kind function.
fn has_kind(typ: &Type, kind: &str) -> bool {
    if kind == "union" {
        return true;
    }
    if is_missing_type(typ) {
        return kind == "error";
    }
    let u = cu(typ);
    if u == Type::TYPE {
        return true;
    }
    kind_name(u.kind()) == kind
}

/// plainPath returns the chain of e if e is a field reference (or this) whose
/// chain has no ?. elements.
fn plain_path(e: &Expr) -> Option<Chain> {
    let Expr::This(this) = e else {
        return None;
    };
    if this.chain.iter().any(|c| c.noneish) {
        return None;
    }
    Some(this.chain.clone())
}

fn string_literal(e: &Expr) -> Option<String> {
    let Expr::Primitive(p) = e else {
        return None;
    };
    match superdb::sup::parse_value(&superdb::Context::new(), &p.value).as_ref() {
        Ok(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

/// hasTest returns the path p and the key k if call is has(p, "k").
fn has_test(call: &sem::CallExpr) -> Option<(Chain, String)> {
    let r = plain_path(&call.args[0])?;
    let key = string_literal(&call.args[1])?;
    Some((r, key))
}

fn is_none_literal(e: &Expr) -> bool {
    matches!(e, Expr::Primitive(p) if p.value == "none")
}

/// isOkTest returns the path p if e is the translation of is_ok(p).
fn is_ok_test(e: &sem::BinaryExpr) -> Option<Chain> {
    if e.op != "!=" {
        return None;
    }
    let Expr::Binary(coalesce) = &*e.lhs else {
        return None;
    };
    if coalesce.op != "??" || !is_none_literal(&coalesce.rhs) || !is_none_literal(&e.rhs) {
        return None;
    }
    let Expr::Call(call) = &*coalesce.lhs else {
        return None;
    };
    if call.tag != "ok" || call.args.len() != 1 {
        return None;
    }
    plain_path(&call.args[0])
}

/// kindTest returns the kind and path p if e is kind(p) == "<kind>" or
/// "<kind>" == kind(p).
fn kind_test(e: &sem::BinaryExpr) -> Option<(String, Chain)> {
    let (mut call, mut lit) = (&*e.lhs, &*e.rhs);
    if let Expr::Call(_) = lit {
        std::mem::swap(&mut call, &mut lit);
    }
    let Expr::Call(kind_call) = call else {
        return None;
    };
    if kind_call.tag != "kind" || kind_call.args.len() != 1 {
        return None;
    }
    let kind = string_literal(lit)?;
    let path = plain_path(&kind_call.args[0])?;
    Some((kind, path))
}

/// assertsType returns true if the type assertion of a value of type typ to
/// target succeeds.
fn asserts_type(typ: &Type, target: &Type) -> bool {
    if typ == target {
        return true;
    }
    if let Type::Union(u) = cu(target)
        && u.iter().any(|t| t == typ)
    {
        return true;
    }
    match cu(typ) {
        Type::Union(u) => u.iter().any(|t| asserts_type(t, target)),
        Type::Option(o) => asserts_type(o.wrapped(), target),
        _ => false,
    }
}

/// fits returns true if a value of type typ, which may be a fused type, may
/// have type target.
fn fits(target: &Type, typ: &Type) -> bool {
    let typ = defuse(typ);
    if typ == *target || has_unknown(&typ) {
        return true;
    }
    match (&typ, target) {
        (Type::Union(u), _) => u.iter().any(|t| fits(target, t)),
        (Type::Record(r), Type::Record(rec)) => {
            for f in rec.iter() {
                match index_of_field(r, &f.name) {
                    Some(k) if fits(&f.ty, &r[k].ty) => {}
                    _ => return false,
                }
            }
            for f in r.iter() {
                if index_of_field(rec, &f.name).is_none() && !fits(&Type::MISSING, &f.ty) {
                    return false;
                }
            }
            true
        }
        (Type::Array(a), Type::Array(b)) | (Type::Set(a), Type::Set(b)) => {
            fits(b.wrapped(), a.wrapped())
        }
        (Type::Map(a), Type::Map(b)) => fits(&b.0, &a.0) && fits(&b.1, &a.1),
        _ => false,
    }
}

impl Translator {
    pub fn ck_narrow(&mut self, typ: &Type, e: &Expr) -> Type {
        self.ck_narrow_by(typ, e, false)
    }

    pub fn ck_narrow_and(&mut self, typ: &Type, lhs: &Expr) -> Type {
        self.ck_narrow_by(typ, lhs, true)
    }

    fn ck_narrow_by(&mut self, typ: &Type, e: &Expr, or_null: bool) -> Type {
        super::grow(|| self.ck_narrow_by_inner(typ, e, or_null))
    }

    fn ck_narrow_by_inner(&mut self, typ: &Type, e: &Expr, or_null: bool) -> Type {
        if has_unknown(typ) {
            return typ.clone();
        }
        type Keep = fn(&Type) -> bool;
        let (cmp_keep, in_keep): (Keep, Keep) = if or_null {
            (not_error_like, not_error_like)
        } else {
            (is_comparable, is_present)
        };
        match e {
            Expr::Binary(e) => {
                let op = e.op.to_lowercase();
                match op.as_str() {
                    "and" => {
                        let t = self.ck_narrow_by(typ, &e.lhs, or_null);
                        return self.ck_narrow_by(&t, &e.rhs, or_null);
                    }
                    "or" => {
                        let lhs = defuse(&self.ck_narrow_by(typ, &e.lhs, or_null));
                        let rhs = defuse(&self.ck_narrow_by(typ, &e.rhs, or_null));
                        let d = defuse(typ);
                        if lhs == d || rhs == d {
                            return typ.clone();
                        }
                        if lhs == rhs {
                            return lhs;
                        }
                        return self.ck_fuse(&[lhs, rhs]);
                    }
                    "in" => {
                        if let Some(r) = plain_path(&e.lhs) {
                            return self.ck_narrow_path(typ, &r, in_keep);
                        }
                    }
                    "==" | "!=" | "<" | "<=" | ">" | ">=" => {
                        if op == "==" {
                            if let Some((r, target)) = self.ck_typeof_test(e) {
                                return self.ck_narrow_is(typ, &r, &target, false);
                            }
                            if let Some((kind, r)) = kind_test(e) {
                                return self.ck_narrow_path_with(typ, &r, &|_, t| {
                                    if has_kind(t, &kind) {
                                        Some(t.clone())
                                    } else {
                                        None
                                    }
                                });
                            }
                        }
                        if let Some(r) = is_ok_test(e) {
                            return self.ck_narrow_path(typ, &r, is_present);
                        }
                        let mut typ = typ.clone();
                        for operand in [&*e.lhs, &*e.rhs] {
                            if let Some(r) = plain_path(operand) {
                                typ = self.ck_narrow_path(&typ, &r, cmp_keep);
                            }
                        }
                        return typ;
                    }
                    _ => {}
                }
            }
            Expr::Call(e) => {
                if e.tag == "is" && e.args.len() == 2 {
                    let r = plain_path(&e.args[0]);
                    let target = self.ck_type_of_type_literal(&e.args[1]);
                    if let (Some(r), Some(target)) = (r, target) {
                        return self.ck_narrow_is(typ, &r, &target, true);
                    }
                } else if e.tag == "is_error" && e.args.len() == 1 {
                    if let Some(r) = plain_path(&e.args[0]) {
                        return self.ck_narrow_path(typ, &r, is_error_like);
                    }
                } else if e.tag == "has"
                    && e.args.len() == 2
                    && let Some((r, key)) = has_test(e)
                {
                    return self.ck_refine_path(typ, &r, &|t, ty| t.ck_with_field(&key, ty));
                }
            }
            Expr::SemiJoin(e) => return self.ck_narrow_by(typ, &e.pred, or_null),
            Expr::Unary(e) if e.op == "!" => match &*e.operand {
                Expr::IsNull(operand) => {
                    if let Some(r) = plain_path(&operand.expr) {
                        return self
                            .ck_narrow_path(typ, &r, |t| not_error_like(t) && cu(t) != Type::NULL);
                    }
                }
                Expr::Call(operand) => {
                    if operand.tag == "is_error"
                        && operand.args.len() == 1
                        && let Some(r) = plain_path(&operand.args[0])
                    {
                        return self.ck_narrow_path(typ, &r, not_error_like);
                    }
                    if operand.tag == "has"
                        && operand.args.len() == 2
                        && let Some((r, key)) = has_test(operand)
                    {
                        return self.ck_refine_path(typ, &r, &|t, ty| t.ck_without_field(&key, ty));
                    }
                }
                _ => {}
            },
            _ => {}
        }
        typ.clone()
    }

    /// narrowCase returns typ, the type of the input of a case of a switch
    /// operator, narrowed by the case.
    pub fn ck_narrow_case(&mut self, typ: &Type, expr: Option<&Expr>, val: Option<&Expr>) -> Type {
        let Some(val) = val else {
            return typ.clone();
        };
        let Some(expr) = expr else {
            return self.ck_narrow(typ, val);
        };
        let test = sem::BinaryExpr {
            node: sem::NONE,
            op: "==".into(),
            lhs: Box::new(expr.clone()),
            rhs: Box::new(val.clone()),
        };
        if kind_test(&test).is_some() {
            return self.ck_narrow(typ, &Expr::Binary(test));
        }
        typ.clone()
    }

    fn ck_narrow_path(&mut self, typ: &Type, path: &Chain, keep: impl Fn(&Type) -> bool) -> Type {
        self.ck_refine_path(typ, path, &|_, t| {
            if keep(t) { Some(t.clone()) } else { None }
        })
    }

    fn ck_narrow_path_with(&mut self, typ: &Type, path: &Chain, keep: &Refiner) -> Type {
        self.ck_refine_path(typ, path, keep)
    }

    fn ck_refine_path(&mut self, typ: &Type, path: &Chain, refine: &Refiner) -> Type {
        match self.ck_narrow_at(&defuse(typ), path, refine) {
            Some(out) => out,
            None => typ.clone(),
        }
    }

    /// narrowAt is refinePath without the fallback and returns None if no
    /// value of typ can satisfy refine at path.
    fn ck_narrow_at(
        &mut self,
        typ: &Type,
        path: &[superdb_dag::ChainElem],
        keep: &Refiner,
    ) -> Option<Type> {
        super::grow(|| self.ck_narrow_at_inner(typ, path, keep))
    }

    fn ck_narrow_at_inner(
        &mut self,
        typ: &Type,
        path: &[superdb_dag::ChainElem],
        keep: &Refiner,
    ) -> Option<Type> {
        let typ = defuse(typ);
        if has_unknown(&typ) {
            return Some(typ);
        }
        let inner = match &typ {
            Type::Named(n) => Some(n.inner().clone()),
            Type::Ref(r) => Some(r.1.clone()),
            _ => None,
        };
        if let Some(inner) = inner {
            // A value of a named (or ref) type keeps its type.
            if path.is_empty() {
                if keep(self, &typ).is_some() {
                    return Some(typ);
                }
                if !matches!(cu(&typ), Type::Union(_)) {
                    return None;
                }
            }
            return self.ck_narrow_at(&inner, path, keep).map(|_| typ);
        }
        if let Type::Union(u) = cu(&typ) {
            let mut types = Vec::new();
            let mut changed = false;
            for t in u.iter() {
                match self.ck_narrow_at(t, path, keep) {
                    None => changed = true,
                    Some(out) => {
                        if out != *t {
                            changed = true;
                        }
                        types.push(out);
                    }
                }
            }
            if types.is_empty() {
                return None;
            }
            if !changed {
                return Some(typ);
            }
            let types = flatten(types);
            if types.len() == 1 {
                return Some(types[0].clone());
            }
            if types.iter().any(super::checker::is_unknown) {
                return Some(Type::ANY);
            }
            return Some(self.sctx.must_lookup_type_union(&types));
        }
        if path.is_empty() {
            return keep(self, &typ);
        }
        match cu(&typ) {
            Type::Record(rec) => {
                let missing_as_null = path[0].nullish;
                let wrapped = |t: &mut Translator, ty: &Type| -> Option<Type> {
                    if is_missing_type(ty) {
                        // A missing value of a SQL column reference is null.
                        keep(t, &Type::NULL)?;
                        return Some(ty.clone());
                    }
                    keep(t, ty)
                };
                let keep: &Refiner = if missing_as_null { &wrapped } else { keep };
                let Some(k) = index_of_field(&rec, &path[0].id) else {
                    self.ck_narrow_at(&Type::MISSING, &path[1..], keep)?;
                    return Some(typ);
                };
                let ftype = self.ck_narrow_at(&rec[k].ty, &path[1..], keep)?;
                if ftype == rec[k].ty {
                    return Some(typ);
                }
                let mut fields: Vec<Field> = rec.to_vec();
                fields[k] = Field::new(fields[k].name.clone(), ftype);
                match self.sctx.lookup_type_record(fields) {
                    Ok(r) => Some(r),
                    Err(_) => Some(typ),
                }
            }
            Type::Primitive(Primitive::Missing) => {
                keep(self, &typ)?;
                Some(typ)
            }
            _ => Some(typ),
        }
    }

    /// narrowIs returns typ with the type of the value at path narrowed by
    /// typeof(path) == <target> or, if assert is true, by is(path, <target>).
    fn ck_narrow_is(&mut self, typ: &Type, path: &Chain, target: &Type, assert: bool) -> Type {
        if let Some(out) = self.ck_narrow_whole(&defuse(typ), path, target) {
            return out;
        }
        if matches!(target, Type::Union(_)) && !assert {
            return typ.clone();
        }
        // A missing value is error("missing") at runtime.
        let err_missing = self.sctx.lookup_type_error(&Type::STRING);
        let target = target.clone();
        self.ck_refine_path(typ, path, &|t, ty| {
            if *ty == target || is_missing_type(ty) && target == err_missing {
                return Some(ty.clone());
            }
            if assert && asserts_type(ty, &target) {
                return Some(ty.clone());
            }
            if fits(&target, ty) {
                return Some(target.clone());
            }
            if let Type::Union(u) = cu(&target)
                && assert
            {
                let members: Vec<Type> = u.iter().filter(|m| fits(m, ty)).cloned().collect();
                if !members.is_empty() {
                    return Some(t.ck_fuse(&members));
                }
            }
            None
        })
    }

    fn ck_narrow_whole(&mut self, typ: &Type, path: &Chain, target: &Type) -> Option<Type> {
        let mut at = typ.clone();
        for elem in path {
            let Type::Record(rec) = cu(&defuse(&at)) else {
                return None;
            };
            let k = index_of_field(&rec, &elem.id)?;
            at = rec[k].ty.clone();
        }
        if defuse(&at) == *target {
            return Some(typ.clone());
        }
        None
    }

    /// typeOfTypeLiteral returns the type of e if e is a type expression or a
    /// literal type value.
    fn ck_type_of_type_literal(&mut self, e: &Expr) -> Option<Type> {
        if let Expr::Primitive(p) = e {
            return match superdb::sup::parse_value(&self.sctx, &p.value).as_ref() {
                Ok(Value::Type(t)) => Some(t.clone()),
                _ => None,
            };
        }
        self.ck_type_of_type_expr(e)
    }

    fn ck_typeof_test(&mut self, e: &sem::BinaryExpr) -> Option<(Chain, Type)> {
        let (mut call, mut lit) = (&*e.lhs, &*e.rhs);
        if let Expr::Call(_) = lit {
            std::mem::swap(&mut call, &mut lit);
        }
        let Expr::Call(typeof_call) = call else {
            return None;
        };
        if typeof_call.tag != "typeof" || typeof_call.args.len() != 1 {
            return None;
        }
        let path = plain_path(&typeof_call.args[0])?;
        let target = self.ck_type_of_type_literal(lit)?;
        Some((path, target))
    }

    /// withField is the refiner for has(p, key).
    fn ck_with_field(&mut self, key: &str, t: &Type) -> Option<Type> {
        match cu(t) {
            Type::Record(rec) => {
                let k = index_of_field(&rec, key)?;
                let (ftype, ok) = self.ck_without_types(&defuse(&rec[k].ty), &is_missing_type);
                if !ok {
                    return None;
                }
                let ftype = ftype.unwrap();
                if t.is_named() || ftype == rec[k].ty {
                    return Some(t.clone());
                }
                let mut fields: Vec<Field> = rec.to_vec();
                fields[k] = Field::new(fields[k].name.clone(), ftype);
                Some(
                    self.sctx
                        .lookup_type_record(fields)
                        .unwrap_or_else(|_| t.clone()),
                )
            }
            Type::Map(_) | Type::Primitive(Primitive::Type) => Some(t.clone()),
            _ => None,
        }
    }

    /// withoutField is the refiner for not has(p, key).
    fn ck_without_field(&mut self, key: &str, t: &Type) -> Option<Type> {
        let Type::Record(rec) = cu(t) else {
            return Some(t.clone());
        };
        let Some(k) = index_of_field(&rec, key) else {
            return Some(t.clone());
        };
        if !has_missing(&rec[k].ty) {
            return None;
        }
        if t.is_named() {
            return Some(t.clone());
        }
        let mut fields: Vec<Field> = rec.to_vec();
        fields.remove(k);
        Some(
            self.sctx
                .lookup_type_record(fields)
                .unwrap_or_else(|_| t.clone()),
        )
    }
}
