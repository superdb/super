//! The type checker.
//!
//! Go: `compiler/semantic/checker.go`.  Go's checker is a struct the
//! translator holds; here its state is [`CheckerState`] and its methods are
//! translator methods prefixed with `ck_`.  Go's nil type is `None`.

use std::collections::HashMap;

use superdb::{Field, Fuser, Primitive, Type};

use super::coerce::Wrapped;
use super::coerce::{self, SuperChecker, under as cu};
use super::sem::{self, Expr, Node, Op};
use super::{Translator, resolver::is_builtin};

pub use super::coerce::is_unknown;

/// An error found by the checker (Go's `errloc`).  `no_such_field` marks
/// Go's errors that wrap `errNoSuchField`.
#[derive(Clone, Debug)]
pub struct ErrLoc {
    pub loc: Node,
    pub err: String,
    pub no_such_field: bool,
}

pub type ErrList = Vec<ErrLoc>;

#[derive(Default)]
pub struct CheckerState {
    /// The result type of each function (by tag) for each type of its
    /// arguments.  (It was keyed by the arguments' type alone, so of two
    /// functions with the same parameters, e.g., two lambdas of `v`
    /// checked on the same type, the second got the first one's type.)
    checked: HashMap<(String, Type), Type>,
    estack: Vec<ErrList>,
    has_super: SuperChecker,
}

impl CheckerState {
    pub fn new() -> CheckerState {
        CheckerState::default()
    }
}

#[derive(Clone, Debug)]
pub struct PathType {
    pub path: Vec<String>,
    pub typ: Type,
}

#[derive(Clone, Debug)]
pub struct Path {
    pub loc: Node,
    pub elems: Vec<String>,
}

const ERR_MISSING: &str = "field may be missing (consider ok() or ?.)";
const ERR_NONE: &str = "none not handled (consider ?? or ?.)";
const ERR_OPTION: &str = "option value not handled (consider ??)";

/// maxSpreadAlternatives limits the number of combinations of union members
/// that formRecordElems considers for spreads of unions.
const MAX_SPREAD_ALTERNATIVES: usize = 64;

/// defuse returns the supertype of a super type, where the supertype of
/// super(all) is any.
pub fn defuse(typ: &Type) -> Type {
    if let Type::Super(s) = typ {
        if *s.wrapped() == Type::ALL {
            return Type::ANY;
        }
        return s.wrapped().clone();
    }
    typ.clone()
}

/// Whether `iterate`'s function, whose argument has type `arg`, may
/// return a value of type `ret`: the same type, where an unknown type on
/// either side (at any depth) matches anything, a named type matches its
/// underlying type, a member of a union matches a member of `arg`, and
/// errors and nulls (which stop the iteration) are allowed.
pub fn iterate_compatible(ret: &Type, arg: &Type) -> bool {
    let (ret, arg) = (defuse(ret.under()), defuse(arg.under()));
    if is_unknown(&ret) || is_unknown(&arg) || ret == arg {
        return true;
    }
    if ret == Type::NULL || matches!(ret, Type::Error(_)) {
        return true;
    }
    if let Type::Union(u) = &ret {
        return u.iter().all(|t| iterate_compatible(t, &arg));
    }
    if let Type::Union(u) = &arg {
        return u.iter().any(|t| iterate_compatible(&ret, t));
    }
    match (&ret, &arg) {
        (Type::Record(r), Type::Record(a)) => {
            r.len() == a.len()
                && r.iter()
                    .zip(a.iter())
                    .all(|(r, a)| r.name == a.name && iterate_compatible(&r.ty, &a.ty))
        }
        (Type::Array(r), Type::Array(a))
        | (Type::Set(r), Type::Set(a))
        | (Type::Option(r), Type::Option(a)) => iterate_compatible(r, a),
        (Type::Map(r), Type::Map(a)) => {
            iterate_compatible(&r.0, &a.0) && iterate_compatible(&r.1, &a.1)
        }
        _ => false,
    }
}

/// Go's `super.Flatten`.
pub fn flatten(types: Vec<Type>) -> Vec<Type> {
    fn add(out: &mut Vec<Type>, t: Type) {
        if let Type::Union(members) = &t {
            for m in members.iter() {
                add(out, m.clone());
            }
        } else {
            out.push(t);
        }
    }
    let mut out = Vec::new();
    for t in types {
        add(&mut out, t);
    }
    superdb::unique_types(out)
}

fn union_members(t: &Type) -> Option<Vec<Type>> {
    match t {
        Type::Union(u) => Some(u.iter().cloned().collect()),
        _ => None,
    }
}

fn index_of_field(fields: &[Field], name: &str) -> Option<usize> {
    fields.iter().position(|f| f.name == name)
}

pub fn is_error_type(typ: &Type) -> bool {
    matches!(defuse(typ).under(), Type::Error(_))
}

pub fn is_missing_type(typ: &Type) -> bool {
    cu(typ) == Type::MISSING
}

/// isNoneType reports whether typ is the type of a plain none.
pub fn is_none_type(typ: &Type) -> bool {
    defuse(typ) == Type::NONE
}

pub fn is_noneish_type(typ: &Type) -> bool {
    let u = cu(typ);
    u == Type::NONE || u == Type::NULL
}

pub fn is_string_keyed_map(typ: &Type) -> bool {
    match cu(typ) {
        Type::Map(m) => cu(&m.0) == Type::STRING,
        _ => false,
    }
}

pub fn is_record_type(typ: &Type) -> bool {
    matches!(cu(typ), Type::Record(_))
}

/// Go's `isUnionType`.
fn is_union_type(typ: &Type) -> bool {
    matches!(cu(typ), Type::Union(_))
}

/// Go's `unionMembers`: `types` with each union in it, such as a named
/// union, replaced by that union's members.
fn flat_union_members<'a>(types: impl Iterator<Item = &'a Type>) -> Vec<Type> {
    let mut out = Vec::new();
    for t in types {
        match cu(t) {
            Type::Union(u) => out.extend(flat_union_members(u.iter())),
            _ => out.push(t.clone()),
        }
    }
    out
}

fn has_field(typ: &Type, field: &str) -> bool {
    match cu(typ) {
        Type::Record(r) => {
            if has_unknown(&cu(typ)) {
                return true;
            }
            index_of_field(&r, field).is_some()
        }
        _ => true,
    }
}

pub fn has_string(typ: &Type) -> bool {
    if is_unknown(typ) {
        return true;
    }
    match cu(typ) {
        Type::Primitive(Primitive::String) | Type::Primitive(Primitive::Null) => true,
        Type::Union(u) => u.iter().any(has_string),
        _ => false,
    }
}

pub fn has_unknown(typ: &Type) -> bool {
    match cu(typ) {
        Type::Union(u) if u.iter().any(has_unknown) => return true,
        Type::Option(o) => return has_unknown(o.wrapped()),
        _ => {}
    }
    is_unknown(typ)
}

pub fn has_missing(typ: &Type) -> bool {
    let u = cu(typ);
    if let Type::Union(members) = &u
        && members.iter().any(has_missing)
    {
        return true;
    }
    u == Type::MISSING
}

pub fn may_be_missing(typ: &Type) -> bool {
    match cu(typ) {
        Type::Union(u) => u.iter().any(has_missing),
        _ => false,
    }
}

pub fn has_none(typ: &Type) -> bool {
    match cu(typ) {
        Type::Union(u) => u.iter().any(has_none),
        u => u == Type::NONE,
    }
}

pub fn has_option(typ: &Type) -> bool {
    match cu(typ) {
        Type::Union(u) if u.iter().any(has_option) => true,
        Type::Option(_) => true,
        _ => false,
    }
}

pub fn has_null_type(typ: &Type) -> bool {
    match cu(typ) {
        Type::Union(u) => u.iter().any(has_null_type),
        u => u == Type::NULL,
    }
}

pub fn deoption(typ: &Type) -> Type {
    match cu(typ) {
        Type::Option(o) => o.wrapped().clone(),
        _ => typ.clone(),
    }
}

fn type_check(typ: &Type, check: &dyn Fn(&Type) -> bool) -> bool {
    if is_unknown(typ) {
        return true;
    }
    match cu(typ) {
        Type::Union(u) => u.iter().any(|t| type_check(t, check)),
        Type::Option(o) => type_check(o.wrapped(), check),
        _ => check(typ),
    }
}

/// isNumber reports whether typ is numeric or null or, for a union, whether
/// each of its types is numeric, null, or an error and at least one isn't an
/// error.
fn is_number(typ: &Type) -> bool {
    if is_unknown(typ) {
        return true;
    }
    match cu(typ) {
        Type::Union(u) => {
            let mut ok = false;
            for t in u.iter() {
                if is_error_type(t) {
                    continue;
                }
                if !is_number(t) {
                    return false;
                }
                ok = true;
            }
            ok
        }
        Type::Option(o) => is_number(o.wrapped()),
        u => {
            let id = u.id();
            coerce::is_number(id) || id == Primitive::Null as u32
        }
    }
}

fn is_timestamp(typ: &Type) -> bool {
    match cu(typ) {
        Type::Union(u) => {
            let mut found = false;
            for t in u.iter() {
                if is_timestamp(t) {
                    found = true;
                } else if cu(t) != Type::NULL {
                    return false;
                }
            }
            found
        }
        u => u.id() == Primitive::Timestamp as u32,
    }
}

fn passes_comparison(typ: &Type) -> bool {
    matches!(
        typ,
        Type::Primitive(Primitive::Null)
            | Type::Primitive(Primitive::None)
            | Type::Primitive(Primitive::Missing)
            | Type::Error(_)
    )
}

/// comparable reports whether some value of type a may equal some value of
/// type b, as required by map indexing.
fn comparable(a: &Type, b: &Type) -> bool {
    if is_unknown(a) || is_unknown(b) {
        return true;
    }
    if let Type::Option(o) = cu(a) {
        return has_none(b) || comparable(o.wrapped(), b);
    }
    if let Type::Option(o) = cu(b) {
        return has_none(a) || comparable(a, o.wrapped());
    }
    if let Type::Union(u) = cu(a) {
        return u.iter().any(|t| comparable(t, b));
    }
    if let Type::Union(u) = cu(b) {
        return u.iter().any(|t| comparable(a, t));
    }
    let (ua, ub) = (cu(a), cu(b));
    let (aid, bid) = (ua.id(), ub.id());
    let null = Primitive::Null as u32;
    if aid == bid || aid == null || bid == null {
        return true;
    }
    if coerce::is_number(aid) {
        return coerce::is_number(bid);
    }
    matches!(
        (&ua, &ub),
        (Type::Record(_), Type::Record(_))
            | (Type::Array(_) | Type::Set(_), Type::Array(_) | Type::Set(_))
            | (Type::Map(_), Type::Map(_))
    )
}

fn coerceable(from: &Type, to: &Type) -> bool {
    if is_unknown(from) || is_unknown(to) {
        return true;
    }
    if let Type::Union(u) = cu(from) {
        return u.iter().any(|t| coerceable(t, to));
    }
    if let Type::Union(u) = cu(to) {
        return u.iter().any(|t| coerceable(from, t));
    }
    let (uf, ut) = (cu(from), cu(to));
    let (fid, tid) = (uf.id(), ut.id());
    let null = Primitive::Null as u32;
    if fid == tid || fid == null || tid == null {
        return true;
    }
    if coerce::is_number(tid) {
        return coerce::is_number(fid);
    }
    matches!(
        (&ut, &uf),
        (Type::Record(_), Type::Record(_))
            | (Type::Array(_) | Type::Set(_), Type::Array(_) | Type::Set(_))
            | (Type::Map(_), Type::Map(_))
    )
}

/// handlesMissing is the set of built-in functions whose purpose is to test or
/// handle missing and error values, so their arguments may be missing.
fn handles_missing(tag: &str) -> bool {
    matches!(
        tag,
        "coalesce"
            | "cidr_match"
            | "grep"
            | "has"
            | "has_error"
            | "is"
            | "is_error"
            | "kind"
            | "typeof"
    )
}

/// castNoneType returns the type of a cast of a plain none to typ.
fn cast_none_type(sctx: &superdb::Context, typ: &Type) -> Type {
    match typ.under() {
        Type::Option(_) => return typ.clone(),
        Type::Union(u) if u.contains(&Type::NONE) => return typ.clone(),
        _ => {}
    }
    if *typ.under() == Type::NONE {
        return typ.clone();
    }
    sctx.lookup_type_option(typ)
}

/// matchesType returns true if every value of type typ has type target in a
/// type assertion.
fn matches_type(typ: &Type, target: &Type) -> bool {
    if typ == target {
        return true;
    }
    if let Type::Union(u) = target.under() {
        return u.iter().any(|t| t == typ);
    }
    false
}

impl Translator {
    // Error stack.

    pub fn push_errs(&mut self) {
        self.checker.estack.push(Vec::new());
    }

    pub fn pop_errs(&mut self) -> ErrList {
        self.checker.estack.pop().unwrap_or_default()
    }

    pub fn keep_errs(&mut self, errs: ErrList) {
        if let Some(top) = self.checker.estack.last_mut() {
            top.extend(errs);
        } else {
            self.flush_errs(errs);
        }
    }

    /// Reports whether the checker holds an error within node `n` on its
    /// stack of errors to report.
    pub fn holds_error_within(&self, n: Node) -> bool {
        let within = |loc: &Node| n.pos() >= 0 && loc.pos() >= n.pos() && loc.pos() <= n.end();
        self.checker.estack.iter().flatten().any(|e| within(&e.loc))
    }

    /// Reports each pending refusal (see `pending_refusals`) whose
    /// expression has no reported error.
    pub fn report_pending_refusals(&mut self) {
        for (n, msg) in std::mem::take(&mut self.pending_refusals) {
            if !self.reporter.has_error_within(n) {
                self.error(n, msg);
            }
        }
    }

    pub fn flush_errs(&mut self, errs: ErrList) {
        for e in errs {
            self.error(e.loc, e.err);
        }
    }

    fn ck_err(&mut self, loc: Node, err: impl Into<String>, no_such_field: bool) {
        let e = ErrLoc {
            loc,
            err: err.into(),
            no_such_field,
        };
        match self.checker.estack.last_mut() {
            Some(top) => top.push(e),
            None => self.error(e.loc, e.err),
        }
    }

    pub fn ck_error(&mut self, loc: Node, err: impl Into<String>) {
        self.ck_err(loc, err, false);
    }

    fn fuser_type(&self, types: &[Type]) -> Type {
        let mut f = Fuser::new(&self.sctx);
        for t in types {
            let _ = f.fuse(t);
        }
        match f.super_type() {
            Some(t) => t,
            None => Type::ANY,
        }
    }

    // Sequences and operators.

    pub fn ck_seq(&mut self, typ: &Type, seq: &[Op]) -> Type {
        let mut typ = typ.clone();
        let ops = super::sem::flat(seq);
        let mut seq = ops.as_slice();
        while !seq.is_empty() {
            typ = defuse(&typ);
            if seq.len() >= 2
                && let Op::Join(join) = seq[1]
            {
                if let Op::Fork(fork) = seq[0] {
                    let types = self.ck_fork(&typ, fork);
                    typ = self.ck_join(&types, join);
                    seq = &seq[2..];
                    continue;
                }
                if let Op::Switch(sw) = seq[0] {
                    let types = self.ck_switch(&typ, sw);
                    typ = self.ck_join(&types, join);
                    seq = &seq[2..];
                    continue;
                }
            }
            typ = self.ck_op(&typ, seq[0]);
            seq = &seq[1..];
        }
        typ
    }

    pub fn ck_op(&mut self, typ: &Type, op: &Op) -> Type {
        super::grow(|| self.ck_op_inner(typ, op))
    }

    fn ck_op_inner(&mut self, typ: &Type, op: &Op) -> Type {
        let unknown = Type::ANY;
        match op {
            Op::Shared(s) => self.ck_seq(typ, &s.seq),
            Op::FileScan(o) => o.typ.clone().unwrap_or(unknown),
            Op::TableScan(o) => o.typ.clone().unwrap_or(unknown),
            Op::HTTPScan(o) => o.typ.clone().unwrap_or(unknown),
            Op::RobotScan(_)
            | Op::DBMetaScan(_)
            | Op::TableMetaScan(_)
            | Op::CommitMetaScan(_)
            | Op::DeleteScan(_) => unknown,
            // Go returns the def's type, which is nil (and then panics
            // downstream) when it's unknown.
            Op::MaterializedScan(o) => self.materialized_defs[o.tag].typ.clone().unwrap_or(unknown),
            Op::NullScan(_) => Type::NULL,
            Op::Aggregate(o) => {
                let agg_paths = self.ck_assignments(typ, &o.aggs);
                let mut key_paths = self.ck_assignments(typ, &o.keys);
                for (k, path) in key_paths.iter_mut().enumerate() {
                    self.ck_group_key(o.keys[k].rhs.node(), &path.typ);
                    path.typ = self.ck_unwrap_options(&path.typ);
                }
                key_paths.extend(agg_paths);
                self.ck_paths_to_type(&key_paths)
            }
            Op::Bad(_) => unknown,
            Op::Count(o) => {
                let mut elems = Vec::new();
                if let Some(Expr::Record(r)) = &o.expr {
                    elems.extend(r.elems.iter().cloned());
                }
                elems.push(sem::RecordElem::Field(sem::FieldElem {
                    node: sem::NONE,
                    name: o.alias.clone(),
                    value: sem::new_literal(
                        o.node,
                        &superdb::Value::Uint64(0),
                        &Type::UINT64,
                        Some(&self.defs),
                    ),
                }));
                self.ck_record_elems(typ, &elems)
            }
            Op::Cut(o) => {
                let paths = self.ck_assignments(typ, &o.args);
                self.ck_paths_to_type(&paths)
            }
            Op::Debug(o) => {
                self.ck_expr(typ, &o.expr);
                typ.clone()
            }
            Op::Distinct(o) => {
                self.ck_expr(typ, &o.expr);
                typ.clone()
            }
            Op::Drop(o) => match self.ck_lvals_to_paths(&o.args) {
                None => unknown,
                Some(drops) => self.ck_drop_paths(typ, &drops),
            },
            Op::Filter(o) => {
                let t = self.ck_expr(typ, &o.expr);
                self.ck_boolean(o.expr.node(), &t);
                self.ck_narrow(typ, &o.expr)
            }
            Op::Fork(o) => {
                let types = self.ck_fork(typ, o);
                self.ck_fuse(&types)
            }
            Op::Fuse(_)
            | Op::Head(_)
            | Op::Output(_)
            | Op::Pass(_)
            | Op::Skip(_)
            | Op::Sort(_)
            | Op::Tail(_)
            | Op::Uniq(_) => typ.clone(),
            Op::Load(_) => unknown,
            Op::Merge(o) => {
                self.ck_sort_exprs(typ, &o.exprs);
                typ.clone()
            }
            Op::Join(o) => {
                self.ck_error(o.node, "join requires two inputs");
                unknown
            }
            Op::Put(o) => {
                let paths = self.ck_assignments(typ, &o.args);
                self.ck_put_paths(typ, &paths)
            }
            // TBD
            Op::Rename(_) => unknown,
            Op::Switch(o) => {
                let types = self.ck_switch(typ, o);
                self.ck_fuse(&types)
            }
            Op::Top(o) => {
                self.ck_sort_exprs(typ, &o.exprs);
                typ.clone()
            }
            Op::Unnest(o) => {
                let t = self.ck_expr(typ, &o.expr);
                let t = self.ck_unnest(o.expr.node(), &t, &o.field);
                match &o.body {
                    Some(b) => self.ck_seq(&t, b),
                    None => t,
                }
            }
            Op::Values(o) => {
                let types = self.ck_exprs(typ, &o.exprs);
                self.ck_values(&types)
            }
            // Go panics on an infer op, which only the optimizer makes.
            Op::Infer(_) => typ.clone(),
        }
    }

    fn ck_fork(&mut self, typ: &Type, fork: &sem::ForkOp) -> Vec<Type> {
        let mut types = Vec::new();
        for seq in &fork.paths {
            types.push(self.ck_seq(typ, seq));
        }
        types
    }

    fn ck_switch(&mut self, typ: &Type, op: &sem::SwitchOp) -> Vec<Type> {
        let mut types = Vec::new();
        let expr_type = self.ck_opt_expr(typ, op.expr.as_ref());
        for cs in &op.cases {
            self.ck_opt_expr(&expr_type, cs.expr.as_ref());
            let narrowed = self.ck_narrow_case(typ, op.expr.as_ref(), cs.expr.as_ref());
            types.push(self.ck_seq(&narrowed, &cs.path));
        }
        types
    }

    fn ck_join(&mut self, types: &[Type], op: &sem::JoinOp) -> Type {
        if types.len() != 2 {
            self.ck_error(op.node, "join requires two query inputs");
            // Go indexes types[0] and types[1] here, which panics for a
            // fork with fewer than two paths.
            if types.len() < 2 {
                return Type::ANY;
            }
        }
        let typ = self.sctx.must_lookup_type_record(vec![
            Field::new(op.left_alias.clone(), types[0].clone()),
            Field::new(op.right_alias.clone(), types[1].clone()),
        ]);
        self.ck_opt_expr(&typ, op.cond.as_ref());
        self.ck_join_type(
            &op.style,
            &op.left_alias,
            &op.right_alias,
            &types[0],
            &types[1],
        )
    }

    /// joinType returns the type of the values produced by a join of the given
    /// style.
    pub fn ck_join_type(
        &mut self,
        style: &str,
        left_alias: &str,
        right_alias: &str,
        left: &Type,
        right: &Type,
    ) -> Type {
        let (mut left, mut right) = (left.clone(), right.clone());
        match style {
            "left" => right = self.ck_or_missing(&right),
            "right" => left = self.ck_or_missing(&left),
            "anti" => {
                return self
                    .sctx
                    .must_lookup_type_record(vec![Field::new(left_alias, left)]);
            }
            _ => {}
        }
        self.sctx.must_lookup_type_record(vec![
            Field::new(left_alias, left),
            Field::new(right_alias, right),
        ])
    }

    /// orMissing returns the type of a field of type typ that may be missing.
    fn ck_or_missing(&mut self, typ: &Type) -> Type {
        if has_unknown(typ) {
            return typ.clone();
        }
        let typ = defuse(typ);
        if has_missing(&typ) {
            return typ;
        }
        let types = flatten(vec![typ, Type::MISSING]);
        let u = self.sctx.must_lookup_type_union(&types);
        self.sctx.must_lookup_type_super(&u)
    }

    /// unnest returns the type of the values produced by unnesting a value of
    /// type typ or, if field isn't empty, the field named field of a record.
    pub fn ck_unnest(&mut self, loc: Node, typ: &Type, field: &str) -> Type {
        self.push_errs();
        let (typ, ok) = if !field.is_empty() {
            self.ck_unnest_field(loc, typ, field)
        } else {
            self.ck_unnest_check(loc, typ)
        };
        let errs = self.pop_errs();
        if !ok {
            self.keep_errs(errs);
        }
        // A None type means the value is always a plain none, so there are
        // no values.
        typ.unwrap_or(Type::ANY)
    }

    fn ck_unnest_elem(&mut self, typ: &Type) -> Option<Type> {
        self.ck_without_plain_none(Some(typ))
    }

    fn ck_unnest_check(&mut self, loc: Node, typ: &Type) -> (Option<Type>, bool) {
        if is_unknown(typ) {
            return (Some(Type::ANY), true);
        }
        if *typ == Type::NONE {
            return (None, true);
        }
        match cu(typ) {
            Type::Error(_) => {
                self.ck_error(loc, "unnested record cannot be an error");
                (Some(Type::ANY), false)
            }
            Type::Union(u) => {
                let mut types = Vec::new();
                let mut ok = false;
                for t in u.iter() {
                    let (typ, tok) = self.ck_unnest_check(loc, t);
                    if tok {
                        if let Some(typ) = typ {
                            types.push(typ);
                        }
                        ok = true;
                    }
                }
                (Some(self.ck_fuse(&types)), ok)
            }
            Type::Option(o) => self.ck_unnest_check(loc, o.wrapped()),
            Type::Array(a) | Type::Set(a) => (self.ck_unnest_elem(a.wrapped()), true),
            _ => {
                self.ck_error(loc, "unnest value must be an array or set");
                (Some(Type::ANY), false)
            }
        }
    }

    fn ck_unnest_field(&mut self, loc: Node, typ: &Type, field: &str) -> (Option<Type>, bool) {
        let Type::Record(rec) = cu(typ) else {
            return (Some(Type::ANY), true);
        };
        let Some(k) = index_of_field(&rec, field) else {
            return (Some(Type::ANY), true);
        };
        let (elem_type, ok) = self.ck_unnest_check(loc, &rec[k].ty);
        let Some(elem_type) = elem_type else {
            return (None, ok);
        };
        let mut fields: Vec<Field> = rec.to_vec();
        fields[k].ty = elem_type;
        match self.sctx.lookup_type_record(fields) {
            Ok(t) => (Some(t), ok),
            Err(_) => (Some(Type::ANY), ok),
        }
    }

    fn ck_assignments(&mut self, input: &Type, assignments: &[sem::Assignment]) -> Vec<PathType> {
        let mut paths = Vec::new();
        for a in assignments {
            let path = match &a.lhs {
                Expr::This(this) => sem::chain_path(&this.chain),
                _ => Vec::new(),
            };
            let typ = self.ck_expr(input, &a.rhs);
            paths.push(PathType { path, typ });
        }
        paths
    }

    fn ck_sort_exprs(&mut self, typ: &Type, exprs: &[sem::SortExpr]) {
        for se in exprs {
            self.ck_expr(typ, &se.expr);
        }
    }

    fn ck_exprs(&mut self, typ: &Type, exprs: &[Expr]) -> Vec<Type> {
        exprs.iter().map(|e| self.ck_expr(typ, e)).collect()
    }

    pub fn ck_opt_expr(&mut self, typ: &Type, e: Option<&Expr>) -> Type {
        match e {
            None => Type::ANY,
            Some(e) => self.ck_expr(typ, e),
        }
    }

    fn ck_box_expr(&mut self, typ: &Type, e: &Option<Box<Expr>>) -> Type {
        self.ck_opt_expr(typ, e.as_deref())
    }

    pub fn ck_expr(&mut self, typ: &Type, e: &Expr) -> Type {
        super::grow(|| self.ck_expr_inner(typ, e))
    }

    fn ck_expr_inner(&mut self, typ: &Type, e: &Expr) -> Type {
        let typ = &defuse(typ);
        let unknown = Type::ANY;
        match e {
            Expr::AggFunc(e) => {
                let mut arg_type = typ.clone();
                if let Some(f) = &e.filter {
                    let ft = self.ck_expr(typ, f);
                    self.ck_not_missing(f.node(), &ft);
                    // The argument is evaluated only for the values where
                    // the filter is true.
                    arg_type = self.ck_narrow(typ, f);
                }
                if let Some(x) = &e.expr {
                    let t = self.ck_expr(&arg_type, x);
                    self.ck_not_missing(x.node(), &t);
                }
                unknown
            }
            Expr::AggRef(_) => unknown,
            Expr::Array(e) => {
                let t = self.ck_array_elems(typ, &e.elems);
                self.ck_array(&t)
            }
            Expr::Bad(_) => unknown,
            Expr::Binary(e) => {
                let lhs = self.ck_expr(typ, &e.lhs);
                let mut rhs_in = typ.clone();
                if e.op.eq_ignore_ascii_case("and") {
                    // The right-hand side matters only when the left-hand
                    // side is true or null (see narrowAnd).
                    rhs_in = self.ck_narrow_and(typ, &e.lhs);
                }
                let rhs = self.ck_expr(&rhs_in, &e.rhs);
                self.ck_binary(&e.op, e.node, e.lhs.node(), e.rhs.node(), &lhs, &rhs)
            }
            Expr::Call(e) => {
                if e.tag == "ok" {
                    return self.ck_ok(typ, e);
                }
                let types: Vec<Type> = e.args.iter().map(|a| self.ck_expr(typ, a)).collect();
                if is_builtin(&e.tag) {
                    return self.ck_call_builtin(e, &types);
                }
                self.ck_call_func(e, &types)
            }
            Expr::Cond(e) => {
                let ct = self.ck_expr(typ, &e.cond);
                self.ck_boolean(e.cond.node(), &ct);
                self.push_errs();
                let narrowed = self.ck_narrow(typ, &e.cond);
                let then_type = self.ck_expr(&narrowed, &e.then);
                let then_errs = self.pop_errs();
                self.push_errs();
                let else_type = self.ck_box_expr(typ, &e.else_);
                let else_errs = self.pop_errs();
                if !then_errs.is_empty() && !else_errs.is_empty() {
                    self.ck_error(
                        then_errs[0].loc,
                        format!("no valid conditional branch found: {}", then_errs[0].err),
                    );
                    self.ck_error(
                        else_errs[0].loc,
                        format!("no valid conditional branch found: {}", else_errs[0].err),
                    );
                }
                self.ck_fuse(&[then_type, else_type])
            }
            Expr::Dot(e) => {
                let t = self.ck_expr(typ, &e.lhs);
                self.ck_deref(e.node, &t, &e.rhs, e.noneish)
            }
            Expr::Index(e) => {
                let ct = self.ck_expr(typ, &e.expr);
                let it = self.ck_expr(typ, &e.index);
                self.ck_index_of(e.expr.node(), e.index.node(), &ct, &it).0
            }
            Expr::IsNull(e) => {
                self.ck_expr(typ, &e.expr);
                Type::BOOL
            }
            Expr::TypeAssert(e) => {
                let t = self.ck_expr(typ, &e.expr);
                self.ck_type_assert(&t, &e.typ)
            }
            Expr::Match(e) => {
                let input = self.ck_expr(typ, &e.expr);
                let mut targets = Vec::new();
                let mut types = Vec::new();
                for mc in &e.cases {
                    targets.push(self.ck_type_of_type_expr(&mc.typ));
                    let it = self.ck_case_input_type(typ, &mc.input);
                    types.push(self.ck_expr(&it, &mc.expr));
                }
                if let Some(x) = &e.else_ {
                    let it = self.ck_box_expr(typ, &e.else_input);
                    types.push(self.ck_expr(&it, x));
                }
                self.ck_match_type(&input, &targets, &types, e.else_.is_some())
            }
            Expr::MapCall(e) => {
                let container_type = self.ck_expr(typ, &e.expr);
                let Some(elem_type) = self.ck_map_elem_type(&container_type) else {
                    self.ck_error(e.expr.node(), "map entity must be an array or set");
                    return unknown;
                };
                self.push_errs();
                let lambda_type = self.ck_expr(&elem_type, &Expr::Call(e.lambda.clone()));
                let errs = self.pop_errs();
                if !errs.is_empty() {
                    self.ck_error(
                        errs[0].loc,
                        format!("in function called from map: {}", errs[0].err),
                    );
                }
                self.ck_map_result_type(&container_type, &lambda_type)
            }
            Expr::IterateCall(e) => {
                let in_type = self.ck_expr(typ, &e.expr);
                self.push_errs();
                let f_type = self.ck_expr(&in_type, &Expr::Call(e.lambda.clone()));
                let errs = self.pop_errs();
                if !errs.is_empty() {
                    self.ck_error(
                        errs[0].loc,
                        format!("in function called from iterate: {}", errs[0].err),
                    );
                }
                if let Some(done) = &e.done {
                    self.push_errs();
                    let done_type = self.ck_expr(&in_type, &Expr::Call(done.clone()));
                    let errs = self.pop_errs();
                    if !errs.is_empty() {
                        self.ck_error(
                            errs[0].loc,
                            format!("in function called from iterate: {}", errs[0].err),
                        );
                    }
                    if let Err(err) = self.ck_iterate_done_type(&done_type) {
                        self.ck_error(done.node, err);
                    }
                }
                match self.ck_iterate_type(&in_type, &f_type) {
                    Ok(t) => t,
                    Err(err) => {
                        self.ck_error(e.lambda.node, err);
                        unknown
                    }
                }
            }
            Expr::Map(e) => {
                let mut key_types = Vec::new();
                let mut val_types = Vec::new();
                for entry in &e.entries {
                    key_types.push(self.ck_expr(typ, &entry.key));
                    val_types.push(self.ck_expr(typ, &entry.value));
                }
                let k = self.ck_fuse(&key_types);
                let v = self.ck_fuse(&val_types);
                self.sctx.lookup_type_map(&k, &v)
            }
            Expr::Primitive(e) => match superdb::sup::parse_value(&self.sctx, &e.value) {
                Err(_) => unknown,
                Ok(v) => v.try_typ(&self.sctx).unwrap_or(unknown),
            },
            Expr::Record(e) => self.ck_record_elems(typ, &e.elems),
            Expr::RegexpMatch(e) => {
                let t = self.ck_expr(typ, &e.expr);
                if !has_string(&t) {
                    self.ck_error(e.expr.node(), "string match must apply to type string");
                }
                Type::BOOL
            }
            Expr::RegexpSearch(e) => {
                let t = self.ck_expr(typ, &e.expr);
                if !has_string(&t) {
                    self.ck_error(e.expr.node(), "string match must apply to type string");
                }
                Type::BOOL
            }
            Expr::SearchTerm(e) => {
                self.ck_expr(typ, &e.expr);
                Type::BOOL
            }
            Expr::Set(e) => {
                let t = self.ck_array_elems(typ, &e.elems);
                self.sctx.lookup_type_set(&t)
            }
            Expr::Slice(e) => {
                if let Some(f) = &e.from {
                    let t = self.ck_expr(typ, f);
                    self.ck_integer(f.node(), &t);
                }
                if let Some(to) = &e.to {
                    let t = self.ck_expr(typ, to);
                    self.ck_integer(to.node(), &t);
                }
                let container = self.ck_expr(typ, &e.expr);
                self.ck_sliceable(e.expr.node(), &container);
                container
            }
            Expr::Subquery(e) => {
                let t = self.ck_seq(typ, &e.body);
                self.ck_subquery(e, &t)
            }
            Expr::This(e) => self.ck_this_expr(e.node, e, typ),
            Expr::Type(_) => Type::TYPE,
            Expr::Unary(e) => {
                let t = self.ck_expr(typ, &e.operand);
                match e.op.as_str() {
                    "-" => self.ck_negate(e.operand.node(), &t),
                    _ => {
                        self.ck_boolean(e.node, &t);
                        Type::BOOL
                    }
                }
            }
            // Go panics on a function reference here.
            Expr::FuncRef(_) => unknown,
        }
    }

    /// subquery returns the type of subquery e whose body's output has type typ.
    pub fn ck_subquery(&mut self, e: &sem::SubqueryExpr, typ: &Type) -> Type {
        if e.array {
            return self.sctx.lookup_type_array(typ);
        }
        if e.sql || !self.may_be_empty(e) {
            return typ.clone();
        }
        self.ck_or_none(typ)
    }

    fn ck_ok(&mut self, typ: &Type, call: &sem::CallExpr) -> Type {
        self.push_errs();
        let t = self.ck_expr(typ, &call.args[0]);
        let errs = self.pop_errs();
        self.ck_check_ok(&t, errs)
    }

    /// checkOk returns the type of ok(e) where typ is the type of e and errs are
    /// the type errors found in e.
    pub fn ck_check_ok(&mut self, typ: &Type, errs: ErrList) -> Type {
        for e in errs {
            if e.no_such_field {
                self.ck_err(e.loc, e.err, true);
            }
        }
        let (t, ok) =
            self.ck_without_types(&defuse(typ), &|t| is_missing_type(t) || is_error_type(t));
        if !ok {
            // The value is always an error or missing so ok() is always none.
            return Type::NONE;
        }
        self.ck_or_none(&t.unwrap())
    }

    /// orNone returns super(typ|none).
    pub fn ck_or_none(&mut self, typ: &Type) -> Type {
        if has_unknown(typ) {
            return typ.clone();
        }
        let typ = defuse(typ);
        if cu(&typ) == Type::NONE {
            return typ;
        }
        let types = flatten(vec![typ, Type::NONE]);
        let u = self.sctx.must_lookup_type_union(&types);
        self.sctx.must_lookup_type_super(&u)
    }

    /// withoutTypes returns typ with the types for which drop is true removed
    /// from it.  It returns false if nothing is left.
    pub fn ck_without_types(
        &mut self,
        typ: &Type,
        drop: &dyn Fn(&Type) -> bool,
    ) -> (Option<Type>, bool) {
        let Type::Union(u) = cu(typ) else {
            return (Some(typ.clone()), !drop(typ));
        };
        let keep: Vec<Type> = u.iter().filter(|t| !drop(t)).cloned().collect();
        match keep.len() {
            0 => (None, false),
            1 => (Some(keep[0].clone()), true),
            n if n == u.len() => (Some(typ.clone()), true),
            _ => (Some(self.ck_union(&keep)), true),
        }
    }

    /// coalesce returns the type of lhs ?? rhs.
    fn ck_coalesce(&mut self, lhs: &Type, rhs: &Type) -> Type {
        if has_unknown(lhs) {
            return self.ck_fuse(&[lhs.clone(), rhs.clone()]);
        }
        let mut types = Vec::new();
        let mut noneish = false;
        let members = match cu(lhs) {
            Type::Union(u) => u.iter().cloned().collect(),
            _ => vec![lhs.clone()],
        };
        for t in members {
            let u = deoption(&t);
            let (typ, ok) = self.ck_without_types(&u, &is_noneish_type);
            if !ok || typ.as_ref() != Some(&t) {
                noneish = true;
            }
            if ok {
                types.push(typ.unwrap());
            }
        }
        if !noneish {
            // lhs is never none or null so lhs ?? rhs is always lhs.
            return lhs.clone();
        }
        types.push(rhs.clone());
        self.ck_fuse(&types)
    }

    pub fn ck_binary(
        &mut self,
        op: &str,
        loc: Node,
        lloc: Node,
        rloc: Node,
        lhs: &Type,
        rhs: &Type,
    ) -> Type {
        let lhs = &defuse(lhs);
        let rhs = &defuse(rhs);
        let unknown = Type::ANY;
        if op != "==" && op != "!=" && op != "??" {
            let ordering = op == "<" || op == "<=" || op == ">" || op == ">=";
            let in_ = op.eq_ignore_ascii_case("in") || op.eq_ignore_ascii_case("not in");
            if has_missing(lhs) {
                self.ck_error(lloc, ERR_MISSING);
                return unknown;
            }
            if has_option(lhs) && !ordering && !in_ || has_none(lhs) {
                let s = self.ck_format_type(lhs);
                self.ck_error(lloc, format!("{s}: {ERR_NONE}"));
                return unknown;
            }
            if has_missing(rhs) {
                self.ck_error(rloc, ERR_MISSING);
                return unknown;
            }
            if has_option(rhs) && !ordering || has_none(rhs) {
                let s = self.ck_format_type(rhs);
                self.ck_error(rloc, format!("{s}: {ERR_NONE}"));
                return unknown;
            }
        }
        match op.to_lowercase().as_str() {
            "and" | "or" => {
                self.ck_boolean(lloc, lhs);
                self.ck_boolean(rloc, rhs);
                Type::BOOL
            }
            "in" | "not in" => {
                self.ck_in(loc, lloc, rloc, lhs, rhs);
                Type::BOOL
            }
            "==" | "!=" | "<" | "<=" | ">" | ">=" => self.ck_comparison(op, loc, lhs, rhs),
            "+" => self.ck_plus(loc, lhs, rhs),
            "-" => self.ck_minus(lloc, rloc, lhs, rhs),
            "*" | "/" | "%" => self.ck_arithmetic(lloc, rloc, lhs, rhs),
            "??" => {
                if !has_unknown(lhs) && may_be_missing(lhs) {
                    self.ck_error(lloc, ERR_MISSING);
                    return unknown;
                }
                self.ck_coalesce(lhs, rhs)
            }
            // Go panics on an unknown operator.
            _ => unknown,
        }
    }

    /// negate checks the operand of unary minus.
    pub fn ck_negate(&mut self, loc: Node, typ: &Type) -> Type {
        let under = defuse(typ);
        if has_missing(&under) {
            self.ck_error(loc, ERR_MISSING);
            return Type::ANY;
        }
        if has_option(&under) || has_none(&under) {
            let s = self.ck_format_type(&under);
            self.ck_error(loc, format!("{s}: {ERR_NONE}"));
            return Type::ANY;
        }
        if !has_unknown(&under) {
            self.ck_number(loc, &under);
        }
        typ.clone()
    }

    pub fn ck_this_expr(&mut self, loc: Node, this: &sem::ThisExpr, typ: &Type) -> Type {
        let mut typ = typ.clone();
        for comp in &this.chain {
            typ = if comp.nullish {
                self.ck_deref_nullish(loc, &typ, &comp.id, comp.noneish)
            } else {
                self.ck_deref(loc, &typ, &comp.id, comp.noneish)
            };
        }
        typ
    }

    /// thisExpr for a sem.Expr that is a ThisExpr.
    pub fn ck_this(&mut self, loc: Node, e: &Expr, typ: &Type) -> Type {
        match e {
            Expr::This(this) => self.ck_this_expr(loc, this, typ),
            _ => self.ck_expr(typ, e),
        }
    }

    /// derefNullish is deref for a nullish field access.
    pub fn ck_deref_nullish(&mut self, loc: Node, typ: &Type, field: &str, noneish: bool) -> Type {
        if is_unknown(typ) {
            return Type::ANY;
        }
        let d = defuse(typ);
        let (rest, ok) = self.ck_without_types(&d, &|t| *t.under() == Type::NULL);
        if !ok {
            return Type::NULL;
        }
        let rest = rest.unwrap();
        let t = self.ck_deref(loc, &rest, field, noneish);
        let mut out = self.ck_missing_as_null(&t);
        if rest != d {
            // The value may be null, in which case the field is null.
            out = self.ck_fuse(&[out, Type::NULL]);
        }
        out
    }

    /// missingAsNone returns typ with any missing type replaced by a plain none.
    fn ck_missing_as_none(&mut self, typ: &Type) -> Type {
        let under = defuse(typ);
        if has_unknown(&under) || !has_missing(&under) {
            return typ.clone();
        }
        let (rest, ok) = self.ck_without_types(&under, &is_missing_type);
        if !ok {
            return Type::NONE;
        }
        self.ck_or_none(&rest.unwrap())
    }

    /// missingAsNull returns typ with any missing type replaced by null.
    pub fn ck_missing_as_null(&mut self, typ: &Type) -> Type {
        let under = defuse(typ);
        if has_unknown(&under) || !has_missing(&under) {
            return typ.clone();
        }
        let (rest, ok) = self.ck_without_types(&under, &is_missing_type);
        if !ok {
            return Type::NULL;
        }
        self.ck_fuse(&[rest.unwrap(), Type::NULL])
    }

    fn ck_array_elems(&mut self, typ: &Type, elems: &[sem::ArrayElem]) -> Type {
        let mut types = Vec::new();
        for elem in elems {
            match elem {
                sem::ArrayElem::Spread(s) => {
                    let st = self.ck_expr(typ, &s.expr);
                    let st = match &st {
                        Type::Array(a) => a.wrapped().clone(),
                        _ => Type::ANY,
                    };
                    types.push(st);
                }
                sem::ArrayElem::Expr(x) => {
                    // A none element is dropped from the array at runtime.
                    let et = self.ck_expr(typ, &x.expr);
                    if !is_none_type(&et) {
                        types.push(et);
                    }
                }
            }
        }
        defuse(&self.fuser_type(&types))
    }

    fn ck_record_elems(&mut self, typ: &Type, elems: &[sem::RecordElem]) -> Type {
        let mut types = Vec::new();
        for elem in elems {
            match elem {
                sem::RecordElem::Spread(s) => {
                    let et = self.ck_expr(typ, &s.expr);
                    if has_unknown(&et) {
                        return Type::ANY;
                    }
                    types.push(et);
                }
                sem::RecordElem::Field(f) => types.push(self.ck_expr(typ, &f.value)),
            }
        }
        self.ck_form_record_elems(elems, &types)
    }

    pub fn ck_form_record_elems(&mut self, elems: &[sem::RecordElem], types: &[Type]) -> Type {
        // The value spread from a union is one of its members, so the record
        // is one of the records formed from each combination of the members
        // of the spread unions.
        let mut alts: Vec<Vec<Type>> = vec![Vec::new()];
        for (k, elem) in elems.iter().enumerate() {
            if !matches!(elem, sem::RecordElem::Spread(_)) {
                continue;
            }
            let Type::Union(u) = cu(&types[k]) else {
                continue;
            };
            if alts.len() * u.len() > MAX_SPREAD_ALTERNATIVES {
                return Type::ANY;
            }
            let mut next = Vec::new();
            for alt in &alts {
                for t in u.iter() {
                    let mut a = alt.clone();
                    a.push(t.clone());
                    next.push(a);
                }
            }
            alts = next;
        }
        if alts[0].is_empty() {
            return self.ck_form_record(elems, types);
        }
        let mut out = Vec::new();
        for alt in &alts {
            let mut alt_types = types.to_vec();
            let mut i = 0;
            for (k, elem) in elems.iter().enumerate() {
                if !matches!(elem, sem::RecordElem::Spread(_)) {
                    continue;
                }
                if let Type::Union(_) = cu(&types[k]) {
                    alt_types[k] = alt[i].clone();
                    i += 1;
                }
            }
            out.push(self.ck_form_record(elems, &alt_types));
        }
        self.ck_fuse(&out)
    }

    fn ck_form_record(&mut self, elems: &[sem::RecordElem], types: &[Type]) -> Type {
        let mut fields: Vec<Field> = Vec::new();
        let mut order: HashMap<String, usize> = HashMap::new();
        for (k, elem) in elems.iter().enumerate() {
            let typ = &types[k];
            match elem {
                sem::RecordElem::Spread(_) => {
                    if has_unknown(typ) {
                        return Type::ANY;
                    }
                    if is_string_keyed_map(typ) {
                        return Type::ANY;
                    }
                    let Type::Record(rec) = cu(typ) else {
                        continue;
                    };
                    for f in rec.iter() {
                        if let Some(&k) = order.get(&f.name) {
                            fields[k] = f.clone();
                        } else {
                            order.insert(f.name.clone(), fields.len());
                            fields.push(f.clone());
                        }
                    }
                }
                sem::RecordElem::Field(f) => {
                    if is_none_type(typ) {
                        // A field whose value is none is deleted from the record.
                        if let Some(k) = order.remove(&f.name) {
                            fields.remove(k);
                            for j in order.values_mut() {
                                if *j > k {
                                    *j -= 1;
                                }
                            }
                        }
                        continue;
                    }
                    // A field whose value may be none may be absent.
                    let typ = self.ck_none_as_missing(typ);
                    if let Some(&k) = order.get(&f.name) {
                        fields[k] = Field::new(f.name.clone(), typ);
                    } else {
                        order.insert(f.name.clone(), fields.len());
                        fields.push(Field::new(f.name.clone(), typ));
                    }
                }
            }
        }
        self.sctx.must_lookup_type_record(fields)
    }

    /// noneAsMissing returns typ with plain none replaced by missing if typ is a
    /// union (or the super value of a union) with plain none as a member.
    pub fn ck_none_as_missing(&mut self, typ: &Type) -> Type {
        if has_unknown(typ) {
            return typ.clone();
        }
        let Type::Union(u) = defuse(typ) else {
            return typ.clone();
        };
        if !u.contains(&Type::NONE) {
            return typ.clone();
        }
        let types: Vec<Type> = u
            .iter()
            .map(|t| {
                if *t == Type::NONE {
                    Type::MISSING
                } else {
                    t.clone()
                }
            })
            .collect();
        let out = self.ck_union_of(flatten(types));
        if matches!(typ, Type::Super(_)) && matches!(out, Type::Union(_)) {
            return self.sctx.must_lookup_type_super(&out);
        }
        out
    }

    /// unionOf returns the single type in types or else the union of types.
    fn ck_union_of(&mut self, types: Vec<Type>) -> Type {
        if types.len() == 1 {
            return types.into_iter().next().unwrap();
        }
        self.ck_union(&types)
    }

    /// formatType formats typ for an error message without its super types.
    pub fn ck_format_type(&mut self, typ: &Type) -> String {
        let t = self.ck_strip_super(typ);
        superdb::sup::format_type(&t)
    }

    fn ck_strip_super(&mut self, typ: &Type) -> Type {
        super::grow(|| match typ {
            // Go's badType is a null type, which formats as null.
            _ if super::is_bad_type(typ) => Type::NULL,
            Type::Super(s) => {
                if *s.wrapped() == Type::ALL {
                    return typ.clone();
                }
                self.ck_strip_super(s.wrapped())
            }
            Type::Record(r) => {
                let mut fields: Vec<Field> = r.to_vec();
                for f in fields.iter_mut() {
                    f.ty = self.ck_strip_super(&f.ty);
                }
                self.sctx
                    .lookup_type_record(fields)
                    .unwrap_or_else(|_| typ.clone())
            }
            Type::Array(a) => {
                let t = self.ck_strip_super(a.wrapped());
                self.sctx.lookup_type_array(&t)
            }
            Type::Set(a) => {
                let t = self.ck_strip_super(a.wrapped());
                self.sctx.lookup_type_set(&t)
            }
            Type::Map(m) => {
                let k = self.ck_strip_super(&m.0);
                let v = self.ck_strip_super(&m.1);
                self.sctx.lookup_type_map(&k, &v)
            }
            Type::Option(o) => {
                let t = self.ck_strip_super(o.wrapped());
                self.sctx.lookup_type_option(&t)
            }
            Type::Error(e) => {
                let t = self.ck_strip_super(e.wrapped());
                self.sctx.lookup_type_error(&t)
            }
            Type::Union(u) => {
                let types: Vec<Type> = u.iter().map(|t| self.ck_strip_super(t)).collect();
                let types = flatten(types);
                if types.len() == 1 {
                    return types[0].clone();
                }
                self.sctx
                    .lookup_type_union(&types)
                    .unwrap_or_else(|| typ.clone())
            }
            _ => typ.clone(),
        })
    }

    fn ck_union(&mut self, types: &[Type]) -> Type {
        if types.iter().any(is_unknown) {
            return Type::ANY;
        }
        self.sctx.must_lookup_type_union(types)
    }

    fn ck_array(&mut self, typ: &Type) -> Type {
        if is_unknown(typ) {
            return typ.clone();
        }
        self.sctx.lookup_type_array(typ)
    }

    pub fn ck_call_builtin(&mut self, call: &sem::CallExpr, args: &[Type]) -> Type {
        let args = self.ck_func_args(&call.tag, &call.args, args);
        if call.tag == "cast" && call.args.len() == 2 {
            return self.ck_cast_type(&args[0], &call.args[1]);
        }
        if call.tag == "some" && args.len() == 1 {
            return self.ck_some_type(&args[0]);
        }
        Type::ANY
    }

    /// someType returns the type of some(x) for x of type typ.
    pub fn ck_some_type(&mut self, typ: &Type) -> Type {
        if has_unknown(typ) || self.checker.has_super.check(typ) {
            return Type::ANY;
        }
        match cu(typ) {
            Type::Option(_) | Type::Error(_) | Type::Primitive(Primitive::Missing) => typ.clone(),
            // some(none) is an error.
            Type::Primitive(Primitive::None) => Type::ANY,
            _ => self.sctx.lookup_type_option(typ),
        }
    }

    /// castType returns the type of a cast of a value of type in to the type
    /// value e.
    pub fn ck_cast_type(&mut self, input: &Type, e: &Expr) -> Type {
        let Expr::Type(te) = e else {
            return Type::ANY;
        };
        let Ok(typ) = self.defs.lookup_type(te.id) else {
            return Type::ANY;
        };
        let Ok(mut typ) = self.sctx.translate_type(&typ) else {
            return Type::ANY;
        };
        if has_missing(&typ) && !has_unknown(input) && !has_missing(input) {
            let (rest, ok) = self.ck_without_types(&typ, &is_missing_type);
            if !ok {
                return Type::ANY;
            }
            typ = rest.unwrap();
        }
        let mut out = typ.clone();
        if has_none(input) {
            if *typ.under() == Type::MISSING {
                // A cast of none to missing is an error, since
                // option(missing) isn't a type.
                return Type::ANY;
            }
            let none = cast_none_type(&self.sctx, &typ);
            if is_none_type(input) {
                return none;
            }
            out = self.ck_fuse(&[typ.clone(), none]);
        }
        if has_null_type(input) && !has_null_type(&typ) {
            if let Type::Option(o) = cu(&typ)
                && !has_null_type(o.wrapped())
            {
                return out;
            }
            return self.ck_fuse(&[out, Type::NULL]);
        }
        out
    }

    fn ck_call_func(&mut self, call: &sem::CallExpr, args: &[Type]) -> Type {
        let Some(f) = self.resolver.funcs.get(&call.tag) else {
            return Type::ANY;
        };
        if args.len() != f.params.len() {
            return Type::ANY;
        }
        let params = f.params.clone();
        let body = f.body.clone();
        let fields: Vec<Field> = params
            .iter()
            .zip(args)
            .map(|(p, t)| Field::new(p.clone(), t.clone()))
            .collect();
        let args_type = self.sctx.must_lookup_type_record(fields);
        let key = (call.tag.clone(), args_type.clone());
        if let Some(t) = self.checker.checked.get(&key) {
            return t.clone();
        }
        // For recursive calls, we use unknown for the base type to halt the
        // recursion then fill the actual type computed from it.
        self.checker.checked.insert(key.clone(), Type::ANY);
        let typ = self.ck_opt_expr(&args_type, body.as_ref());
        self.checker.checked.insert(key, typ.clone());
        typ
    }

    pub fn ck_paths_to_type(&mut self, paths: &[PathType]) -> Type {
        let empty = self.sctx.must_lookup_type_record(Vec::new());
        self.ck_put_paths(&empty, paths)
    }

    pub fn ck_drop_paths(&mut self, typ: &Type, drops: &[Path]) -> Type {
        let mut typ = Some(typ.clone());
        for drop in drops {
            typ = match typ {
                Some(t) => self.ck_drop_path(&t, &drop.loc, &drop.elems),
                // Go passes a nil type on, which its next dropPath
                // treats as a non-record.
                None => None,
            };
        }
        typ.unwrap_or(Type::ANY)
    }

    fn ck_drop_path(&mut self, typ: &Type, loc: &Node, elems: &[String]) -> Option<Type> {
        if elems.is_empty() {
            return None;
        }
        // Drop passes through non-record values.
        let Some((mut types, pick)) = pick_rec(typ) else {
            return Some(typ.clone());
        };
        let Type::Record(rec) = cu(&types[pick]) else {
            return Some(typ.clone());
        };
        let Some(off) = index_of_field(&rec, &elems[0]) else {
            if !has_unknown(typ) {
                self.ck_error(
                    *loc,
                    format!("no such field {}", super::scope::quote(&elems[0])),
                );
            }
            return Some(Type::ANY);
        };
        let mut fields: Vec<Field> = rec.to_vec();
        match self.ck_drop_path(&fields[off].ty.clone(), loc, &elems[1..]) {
            None => {
                fields.remove(off);
            }
            Some(child) => fields[off].ty = child,
        }
        types[pick] = self.sctx.must_lookup_type_record(fields);
        if types.len() > 1 {
            return Some(self.ck_union(&flatten(types)));
        }
        Some(types.into_iter().next().unwrap())
    }

    pub fn ck_put_paths(&mut self, in_type: &Type, puts: &[PathType]) -> Type {
        if is_string_keyed_map(in_type) {
            let Type::Map(m) = cu(in_type) else {
                unreachable!()
            };
            return self.ck_put_map(&m.0, &m.1, puts);
        }
        let Type::Record(_) = cu(in_type) else {
            return Type::ANY;
        };
        let mut rec_type = cu(in_type);
        for put in puts {
            // A field whose value is a plain none disappears from the record,
            // so it may be missing.
            let mut leaf = self.ck_none_as_missing(&put.typ);
            if is_none_type(&leaf) {
                leaf = Type::MISSING;
            }
            let typ = self.ck_put_into(Some(&rec_type), &put.path, &leaf);
            if !matches!(typ, Type::Record(_)) {
                return Type::ANY;
            }
            rec_type = typ;
        }
        rec_type
    }

    /// putMap returns the type of the result of putting puts into a map.
    fn ck_put_map(&mut self, key: &Type, val: &Type, puts: &[PathType]) -> Type {
        let mut types = vec![val.clone()];
        for put in puts {
            if put.path.len() != 1 {
                return Type::ANY;
            }
            let typ = defuse(&put.typ);
            let (rest, ok) =
                self.ck_without_types(&typ, &|t| is_none_type(t) || is_missing_type(t));
            if ok {
                types.push(rest.unwrap());
            }
        }
        let v = self.ck_fuse(&types);
        self.sctx.lookup_type_map(key, &v)
    }

    fn ck_put_into(&mut self, rec_type: Option<&Type>, path: &[String], leaf: &Type) -> Type {
        if path.is_empty() {
            return leaf.clone();
        }
        if let Some(Type::Record(rec)) = rec_type {
            let mut fields: Vec<Field> = rec.to_vec();
            if let Some(index) = index_of_field(&fields, &path[0]) {
                let typ = fields[index].ty.clone();
                if path.len() > 1 && has_unknown(&typ) {
                    fields[index].ty = Type::ANY;
                } else if path.len() > 1 && is_string_keyed_map(&typ) {
                    let Type::Map(m) = cu(&typ) else {
                        unreachable!()
                    };
                    fields[index].ty = self.ck_put_map(
                        &m.0,
                        &m.1,
                        &[PathType {
                            path: path[1..].to_vec(),
                            typ: leaf.clone(),
                        }],
                    );
                } else {
                    let inner = cu(&defuse(&typ));
                    let inner = if matches!(inner, Type::Record(_)) {
                        Some(inner)
                    } else {
                        None
                    };
                    fields[index].ty = self.ck_put_into(inner.as_ref(), &path[1..], leaf);
                }
            } else {
                let t = self.ck_put_into(None, &path[1..], leaf);
                fields.push(Field::new(path[0].clone(), t));
            }
            return self.sctx.must_lookup_type_record(fields);
        }
        let t = self.ck_put_into(None, &path[1..], leaf);
        self.sctx
            .must_lookup_type_record(vec![Field::new(path[0].clone(), t)])
    }

    pub fn ck_lvals_to_paths(&mut self, exprs: &[Expr]) -> Option<Vec<Path>> {
        let mut paths = Vec::new();
        for e in exprs {
            let Expr::This(this) = e else {
                return None;
            };
            paths.push(Path {
                loc: this.node,
                elems: sem::chain_path(&this.chain),
            });
        }
        Some(paths)
    }

    pub fn ck_fuse(&mut self, types: &[Type]) -> Type {
        if types.is_empty() {
            return Type::ANY;
        }
        if types.len() == 1 {
            return types[0].clone();
        }
        defuse(&self.fuser_type(types))
    }

    pub fn ck_boolean(&mut self, loc: Node, typ: &Type) -> bool {
        if has_option(typ) {
            let s = self.ck_format_type(typ);
            self.ck_error(loc, format!("{s}: {ERR_OPTION}"));
            return false;
        }
        let ok = type_check(typ, &|t| {
            let t = cu(t);
            t == Type::BOOL || t == Type::NULL
        });
        if !ok {
            let s = self.ck_format_type(typ);
            self.ck_error(
                loc,
                format!(
                    "boolean type required, encountered type {}",
                    super::scope::quote(&s)
                ),
            );
        }
        ok
    }

    pub fn ck_integer(&mut self, loc: Node, typ: &Type) -> bool {
        let ok = type_check(typ, &|t| coerce::is_integer(t.id()));
        if !ok {
            let s = self.ck_format_type(typ);
            self.ck_error(loc, format!("integer type required, encountered {s}"));
        }
        ok
    }

    fn ck_number(&mut self, loc: Node, typ: &Type) -> bool {
        let ok = is_number(typ);
        if !ok {
            let s = self.ck_format_type(typ);
            self.ck_error(loc, format!("numeric type required, encountered {s}"));
        }
        ok
    }

    pub fn ck_deref(&mut self, loc: Node, in_type: &Type, field: &str, noneish: bool) -> Type {
        super::grow(|| self.ck_deref_inner(loc, in_type, field, noneish))
    }

    fn ck_deref_inner(&mut self, loc: Node, in_type: &Type, field: &str, noneish: bool) -> Type {
        let unknown = Type::ANY;
        if is_unknown(in_type) {
            return unknown;
        }
        let q = super::scope::quote(field);
        match cu(in_type) {
            Type::Map(m) => self.ck_index_map(loc, &m.0, &m.1, &Type::STRING).0,
            Type::Record(rec) => {
                let Some(which) = index_of_field(&rec, field) else {
                    if !has_unknown(&cu(in_type)) {
                        self.ck_err(loc, format!("no such field {q}"), true);
                    }
                    return unknown;
                };
                let field_type = rec[which].ty.clone();
                if noneish {
                    // e?.f is a plain none when field f may be missing from e.
                    return self.ck_missing_as_none(&field_type);
                }
                field_type
            }
            Type::Union(u) => {
                let union = Type::Union(u.clone());
                let ut = if u.iter().any(is_union_type) {
                    // Check a union in this one, such as a named union, by
                    // its members.
                    let members = superdb::unique_types(flat_union_members(u.iter()));
                    self.sctx.must_lookup_type_union(&members)
                } else {
                    union.clone()
                };
                let Type::Union(u) = &ut else {
                    unreachable!("a union type")
                };
                if has_none(&ut) {
                    if !noneish {
                        let s = self.ck_format_type(&union);
                        self.ck_error(loc, format!("{s}: {ERR_NONE}"));
                        return unknown;
                    }
                    let (rest, ok) = self.ck_without_types(&ut, &is_none_type);
                    if !ok {
                        return Type::NONE;
                    }
                    let t = self.ck_deref(loc, &rest.unwrap(), field, noneish);
                    return self.ck_or_none(&t);
                }
                let mut types = Vec::new();
                let mut failed = Vec::new();
                let mut found = false;
                let mut none = false;
                let string_map = u.iter().any(is_string_keyed_map);
                for t in u.iter() {
                    if *t == Type::NULL {
                        types.push(t.clone());
                        continue;
                    }
                    if noneish && !has_field(t, field) {
                        none = true;
                        continue;
                    }
                    if string_map && is_record_type(t) && !has_field(t, field) {
                        continue;
                    }
                    self.push_errs();
                    let ft = self.ck_deref(loc, t, field, noneish);
                    if self.pop_errs().is_empty() {
                        types.push(ft);
                        if *t != Type::MISSING {
                            found = true;
                        }
                    } else {
                        failed.push(t.clone());
                    }
                }
                if types.is_empty() || none && !found {
                    let s = self.ck_format_type(in_type);
                    self.ck_err(loc, format!("no such field {q}: . applied to {s}"), true);
                    return unknown;
                }
                if !failed.is_empty() {
                    let fu = self.ck_union_of(failed);
                    let fs = self.ck_format_type(&fu);
                    let s = self.ck_format_type(in_type);
                    let err = format!("no such field {q}: . applied to {fs} in {s}");
                    self.ck_err(loc, err, !found);
                }
                let mut out = self.ck_fuse(&types);
                if none {
                    out = self.ck_or_none(&out);
                }
                out
            }
            Type::Option(o) => {
                if !noneish {
                    let s = self.ck_format_type(in_type);
                    self.ck_error(loc, format!("{s}: {ERR_NONE}"));
                    return unknown;
                }
                let t = self.ck_deref(loc, o.wrapped(), field, noneish);
                self.ck_or_none(&t)
            }
            Type::Primitive(Primitive::None) => {
                if !noneish {
                    let s = self.ck_format_type(in_type);
                    self.ck_error(loc, format!("{s}: {ERR_NONE}"));
                    return unknown;
                }
                Type::NONE
            }
            Type::Primitive(Primitive::Type) => Type::TYPE,
            Type::Primitive(Primitive::Missing) => Type::MISSING,
            _ => {
                let s = self.ck_format_type(in_type);
                self.ck_err(loc, format!("no such field {q}: . applied to {s}"), true);
                unknown
            }
        }
    }

    /// in checks the operands of the in operator.
    fn ck_in(&mut self, loc: Node, lloc: Node, rloc: Node, lhs: &Type, rhs: &Type) {
        let Some(typ) = self.ck_uncontaining(lhs, rhs) else {
            return;
        };
        let loc = match &typ {
            Type::Array(_) | Type::Set(_) | Type::Record(_) | Type::Map(_) => lloc,
            Type::Primitive(Primitive::Net) => rloc,
            _ => loc,
        };
        self.ck_error(loc, coerce::in_mismatch(&typ));
    }

    fn ck_uncontaining(&mut self, a: &Type, b: &Type) -> Option<Type> {
        let (a, b) = (cu(a), cu(b));
        if is_unknown(&a) || is_unknown(&b) {
            return None;
        }
        if let Type::Option(o) = &a {
            return self.ck_uncontaining(o.wrapped(), &b);
        }
        if let Type::Union(u) = &a {
            for t in u.iter() {
                if let Some(t) = self.ck_uncontaining(t, &b) {
                    return Some(t);
                }
            }
            return None;
        }
        if let Type::Union(u) = &b {
            for t in u.iter() {
                if let Some(t) = self.ck_uncontaining(&a, t) {
                    return Some(t);
                }
            }
            return None;
        }
        if passes_comparison(&a)
            || passes_comparison(&b)
            || coerce::containable(&self.sctx, &mut self.checker.has_super, &a, &b)
        {
            return None;
        }
        Some(b)
    }

    /// comparison checks the operands of a comparison operator.
    pub fn ck_comparison(&mut self, op: &str, loc: Node, lhs: &Type, rhs: &Type) -> Type {
        let (mut lhs, mut rhs) = (defuse(lhs), defuse(rhs));
        let equality = op == "==" || op == "!=";
        let passes = |t: &Type| {
            let t = cu(t);
            t != Type::NONE && passes_comparison(&t)
        };
        let (l, lok) = self.ck_without_types(&lhs, &passes);
        let (r, rok) = self.ck_without_types(&rhs, &passes);
        if lok && rok {
            let (mut l, mut r) = (l.unwrap(), r.unwrap());
            if let (Type::Option(lo), Type::Option(ro)) = (cu(&l), cu(&r)) {
                // Options compare their payloads, and none equals only none.
                lhs = lo.wrapped().clone();
                rhs = ro.wrapped().clone();
                l = lhs.clone();
                r = rhs.clone();
            }
            for (p0, p1) in [(&l, &r), (&r, &l)] {
                if !equality && has_option(p0) && !is_unknown(&cu(p1)) {
                    self.ck_error(
                        loc,
                        format!("{}: {ERR_OPTION}", superdb::sup::format_type(p0)),
                    );
                    return Type::BOOL;
                }
            }
        }
        if !self.ck_compares(&lhs, &rhs, equality) {
            self.ck_error(loc, coerce::type_mismatch(op, &lhs, &rhs));
        }
        Type::BOOL
    }

    fn ck_compares(&mut self, a: &Type, b: &Type, payloads: bool) -> bool {
        let (mut a, mut b) = (cu(a), cu(b));
        if payloads {
            a = cu(&deoption(&a));
            b = cu(&deoption(&b));
        }
        if is_unknown(&a) || is_unknown(&b) {
            return true;
        }
        if let Type::Union(u) = &a {
            return u.iter().all(|t| self.ck_compares(t, &b, payloads));
        }
        if let Type::Union(u) = &b {
            return u.iter().all(|t| self.ck_compares(&a, t, payloads));
        }
        if passes_comparison(&a) || passes_comparison(&b) {
            return true;
        }
        coerce::comparison_type(&self.sctx, &mut self.checker.has_super, &a, &b).is_some()
    }

    fn ck_arithmetic(&mut self, lloc: Node, rloc: Node, lhs: &Type, rhs: &Type) -> Type {
        if has_unknown(lhs) || has_unknown(rhs) {
            return Type::ANY;
        }
        self.ck_number(lloc, lhs);
        self.ck_number(rloc, rhs);
        self.ck_fuse(&[lhs.clone(), rhs.clone()])
    }

    fn ck_minus(&mut self, lloc: Node, rloc: Node, lhs: &Type, rhs: &Type) -> Type {
        let typ = self.ck_arithmetic(lloc, rloc, lhs, rhs);
        // The difference of two timestamps is a duration.
        if is_timestamp(lhs) && is_timestamp(rhs) {
            if has_null_type(&typ) {
                return self.ck_fuse(&[Type::DURATION, Type::NULL]);
            }
            return Type::DURATION;
        }
        typ
    }

    fn ck_plus(&mut self, loc: Node, lhs: &Type, rhs: &Type) -> Type {
        if has_unknown(lhs) || has_unknown(rhs) {
            return Type::ANY;
        }
        if is_number(lhs) && is_number(rhs) {
            return self.ck_fuse(&[lhs.clone(), rhs.clone()]);
        }
        let (l, r) = (self.ck_format_type(lhs), self.ck_format_type(rhs));
        self.ck_error(loc, format!("type mismatch: {l} + {r}"));
        Type::ANY
    }

    /// listTypes returns the array and set types that a value of type typ may
    /// have, or the unknown type if typ is unknown.
    fn ck_list_types(&mut self, typ: &Type) -> Vec<Type> {
        if is_unknown(typ) {
            return vec![Type::ANY];
        }
        match cu(typ) {
            t @ (Type::Array(_) | Type::Set(_)) => vec![t],
            Type::Union(u) => {
                let mut out = Vec::new();
                for t in u.iter() {
                    out.extend(self.ck_list_types(t));
                }
                out
            }
            Type::Option(o) => self.ck_list_types(o.wrapped()),
            _ => Vec::new(),
        }
    }

    /// mapElemType returns the type of the elements that map() passes to its
    /// function for a value of type typ, or None if typ can't be an array or set.
    pub fn ck_map_elem_type(&mut self, typ: &Type) -> Option<Type> {
        let list_types = self.ck_list_types(typ);
        if list_types.is_empty() {
            return None;
        }
        let mut types = Vec::new();
        for lt in &list_types {
            match lt {
                Type::Array(a) | Type::Set(a) => types.push(defuse(a.wrapped())),
                _ => return Some(Type::ANY),
            }
        }
        Some(self.ck_fuse(&types))
    }

    /// The type of `iterate(x, &f, ...)` for `x` of type `in_type` and
    /// `f(x)` of type `f_type`, or an error if `f` can return a value
    /// whose type `x` can't have (see [`iterate_compatible`]).
    pub fn ck_iterate_type(&mut self, in_type: &Type, f_type: &Type) -> Result<Type, String> {
        let in_type = defuse(in_type);
        let f_type = defuse(f_type);
        if is_unknown(&in_type) || is_unknown(&f_type) {
            return Ok(Type::ANY);
        }
        if in_type == f_type {
            return Ok(in_type);
        }
        if iterate_compatible(&f_type, &in_type) {
            return Ok(f_type);
        }
        let f = self.ck_format_type(&f_type);
        let x = self.ck_format_type(&in_type);
        Err(format!(
            "iterate: function must return the type of its argument: it returns {f} for {x}"
        ))
    }

    /// Checks that `iterate`'s done function, of type `typ`, returns a
    /// Boolean.
    pub fn ck_iterate_done_type(&mut self, typ: &Type) -> Result<(), String> {
        let typ = defuse(typ);
        if is_unknown(&typ) {
            return Ok(());
        }
        let ok = flatten(vec![typ.clone()]).iter().all(|t| {
            *t.under() == Type::BOOL || *t == Type::NULL || matches!(t.under(), Type::Error(_))
        });
        if ok {
            return Ok(());
        }
        let s = self.ck_format_type(&typ);
        Err(format!(
            "iterate: done function must return a bool, not {s}"
        ))
    }

    pub fn ck_map_result_type(&mut self, typ: &Type, elem_type: &Type) -> Type {
        let (mut is_array, mut is_set) = (false, false);
        for lt in self.ck_list_types(typ) {
            match lt {
                Type::Array(_) => is_array = true,
                Type::Set(_) => is_set = true,
                _ => return Type::ANY,
            }
        }
        match (is_array, is_set) {
            (true, true) => Type::ANY,
            (true, false) => self.sctx.lookup_type_array(elem_type),
            (false, true) => self.sctx.lookup_type_set(elem_type),
            _ => Type::ANY,
        }
    }

    pub fn ck_index_of(
        &mut self,
        cloc: Node,
        iloc: Node,
        container: &Type,
        index: &Type,
    ) -> (Type, bool) {
        if has_unknown(container) {
            return (Type::ANY, true);
        }
        match cu(container) {
            Type::Array(a) | Type::Set(a) => {
                self.push_errs();
                self.ck_integer(iloc, index);
                let errs = self.pop_errs();
                if !errs.is_empty() {
                    self.keep_errs(errs);
                    return (a.wrapped().clone(), false);
                }
                (a.wrapped().clone(), true)
            }
            Type::Record(r) => {
                let ok = type_check(index, &|t| {
                    let id = cu(t).id();
                    id == Primitive::String as u32
                        || coerce::is_integer(id)
                        || id == Primitive::Null as u32
                });
                if !ok {
                    self.ck_error(iloc, "string or integer type required to index record");
                }
                let types: Vec<Type> = r.iter().map(|f| f.ty.clone()).collect();
                (self.ck_fuse(&types), true)
            }
            Type::Map(m) => {
                if !comparable(&m.0, index) {
                    self.ck_error(iloc, "type mismatch indexing map");
                    return (m.1.clone(), false);
                }
                (m.1.clone(), true)
            }
            Type::Union(u) => {
                self.push_errs();
                let mut types = Vec::new();
                let mut valid = false;
                for t in u.iter() {
                    let (typ, ok) = self.ck_index_of(cloc, iloc, t, index);
                    if ok {
                        types.push(typ);
                        valid = true;
                    }
                }
                let errs = self.pop_errs();
                if !valid {
                    self.keep_errs(errs);
                }
                (self.ck_fuse(&types), valid)
            }
            Type::Option(o) => self.ck_index_of(cloc, iloc, o.wrapped(), index),
            Type::Primitive(Primitive::Type) => {
                let ok = type_check(index, &|t| {
                    let id = cu(t).id();
                    id == Primitive::String as u32 || coerce::is_integer(id)
                });
                if !ok {
                    self.ck_error(iloc, "string or integer type required to index type value");
                    return (Type::ANY, false);
                }
                (Type::TYPE, true)
            }
            _ => {
                self.ck_error(cloc, "indexed entity is not indexable");
                (Type::ANY, false)
            }
        }
    }

    fn ck_index_map(&mut self, loc: Node, key: &Type, val: &Type, index: &Type) -> (Type, bool) {
        if is_unknown(index) {
            return (Type::ANY, true);
        }
        if !coerceable(index, key) {
            self.ck_error(loc, "type mismatch between map key and index");
            return (Type::ANY, false);
        }
        (val.clone(), true)
    }

    pub fn ck_sliceable(&mut self, loc: Node, typ: &Type) {
        if has_unknown(typ) {
            return;
        }
        match cu(typ) {
            Type::Array(_)
            | Type::Set(_)
            | Type::Record(_)
            | Type::Primitive(Primitive::String)
            | Type::Primitive(Primitive::Bytes) => {}
            _ => self.ck_error(loc, "sliced entity is not sliceable"),
        }
    }

    pub fn ck_agg_func(
        &mut self,
        _name: &str,
        arg: Option<Node>,
        arg_type: &Type,
        filter: Option<Node>,
        filter_type: &Type,
    ) -> Type {
        // An aggregate function skips none values but a field that may be
        // absent must be converted to none with ok().
        if let Some(arg) = arg {
            self.ck_not_missing(arg, arg_type);
        }
        let floc = filter.unwrap_or(sem::NONE);
        if filter.is_none() || self.ck_not_missing(floc, filter_type) {
            self.ck_boolean(floc, filter_type);
        }
        Type::ANY
    }

    /// groupKey checks the type of a grouping expression.
    pub fn ck_group_key(&mut self, loc: Node, typ: &Type) {
        self.ck_not_missing(loc, typ);
    }

    /// unwrapOptions returns the type of the values of type typ with their
    /// options unwrapped, as for group keys.
    pub fn ck_unwrap_options(&mut self, typ: &Type) -> Type {
        if has_unknown(typ) || !has_option(&defuse(typ)) {
            return typ.clone();
        }
        let under = cu(&defuse(typ));
        let types = match &under {
            Type::Union(u) => u.iter().cloned().collect(),
            _ => vec![under.clone()],
        };
        let mut out = Vec::new();
        for t in types {
            if let Type::Option(o) = cu(&t) {
                out.push(defuse(o.wrapped()));
                out.push(Type::NONE);
            } else {
                out.push(t);
            }
        }
        let u = self.sctx.must_lookup_type_union(&flatten(out));
        self.sctx.must_lookup_type_super(&u)
    }

    /// mayBeNoneKey reports whether a group key whose expression has type typ
    /// may be a plain none.
    pub fn ck_may_be_none_key(&mut self, typ: &Type) -> bool {
        has_unknown(typ) || {
            let u = self.ck_unwrap_options(typ);
            has_none(&defuse(&u))
        }
    }

    /// result reports an error at loc if typ, the type of a value the query
    /// produces, may be missing.
    pub fn ck_result(&mut self, loc: Node, typ: &Type) {
        let typ = defuse(typ);
        if !has_unknown(&typ) && may_be_missing(&typ) {
            self.ck_error(loc, ERR_MISSING);
        }
    }

    /// values returns the type of the output of a values operator.
    pub fn ck_values(&mut self, types: &[Type]) -> Type {
        let mut out = Vec::new();
        for typ in types {
            if let Some(t) = self.ck_without_plain_none(Some(typ)) {
                out.push(t);
            }
        }
        self.ck_fuse(&out)
    }

    /// withoutPlainNone returns typ with plain none removed from it, or None
    /// if nothing is left.
    fn ck_without_plain_none(&mut self, typ: Option<&Type>) -> Option<Type> {
        let typ = typ?;
        if has_unknown(typ) {
            return Some(typ.clone());
        }
        if defuse(typ).is_named() {
            return Some(typ.clone());
        }
        let sup = match typ {
            Type::Super(s) => Some(s.wrapped().clone()),
            _ => None,
        };
        let (out, ok) = self.ck_without_types(&defuse(typ), &|t| *t == Type::NONE);
        if !ok {
            return None;
        }
        let out = out.unwrap();
        if let Some(sup) = sup
            && out != sup
            && matches!(out, Type::Union(_))
        {
            return Some(self.sctx.must_lookup_type_super(&out));
        }
        Some(out)
    }

    /// funcArgs reports an error for each argument of a call to the built-in
    /// function tag whose type may be missing.
    pub fn ck_func_args(&mut self, tag: &str, args: &[Expr], types: &[Type]) -> Vec<Type> {
        if handles_missing(tag) {
            return types.to_vec();
        }
        let mut out = types.to_vec();
        for (k, arg) in args.iter().enumerate() {
            if k >= types.len() {
                break;
            }
            if let Expr::FuncRef(_) = arg {
                continue;
            }
            if self.ck_not_missing(arg.node(), &types[k]) {
                continue;
            }
            let (t, ok) = self.ck_without_types(&defuse(&types[k]), &is_missing_type);
            if ok {
                out[k] = t.unwrap();
            }
        }
        out
    }

    /// notMissing reports an error at loc if typ may be missing.
    pub fn ck_not_missing(&mut self, loc: Node, typ: &Type) -> bool {
        let typ = defuse(typ);
        if has_unknown(&typ) || !has_missing(&typ) {
            return true;
        }
        self.ck_error(loc, ERR_MISSING);
        false
    }

    /// typeAssert returns the type of a type assertion of a value of type in
    /// to the type of the type expression e.
    pub fn ck_type_assert(&mut self, input: &Type, e: &Expr) -> Type {
        let Some(target) = self.ck_type_of_type_expr(e) else {
            return Type::ANY;
        };
        let mut types = vec![target.clone()];
        if target.is_named()
            && let Type::Union(u) = cu(&target)
        {
            types.extend(u.iter().cloned());
        }
        if !has_unknown(input) {
            let d = defuse(input);
            let members = match cu(&d) {
                Type::Union(u) => u.iter().cloned().collect(),
                _ => vec![d],
            };
            for t in members {
                if (is_error_type(&t) || is_missing_type(&t)) && t != target {
                    types.push(t);
                }
            }
        }
        let f = self.ck_fuse(&types);
        self.ck_or_none(&f)
    }

    /// typeOfTypeExpr returns the type of the type expression e or None if it
    /// isn't known.
    pub fn ck_type_of_type_expr(&mut self, e: &Expr) -> Option<Type> {
        let Expr::Type(te) = e else {
            return None;
        };
        let typ = self.defs.lookup_type(te.id).ok()?;
        self.sctx.translate_type(&typ).ok()
    }

    fn ck_case_input_type(&mut self, typ: &Type, input: &Expr) -> Type {
        match input {
            Expr::TypeAssert(e) => self.ck_type_of_type_expr(&e.typ).unwrap_or(Type::ANY),
            Expr::Record(e) => {
                let mut fields = Vec::new();
                for (k, elem) in e.elems.iter().enumerate() {
                    let sem::RecordElem::Field(f) = elem else {
                        return Type::ANY;
                    };
                    let mut ftyp = self.ck_expr(typ, &f.value);
                    if k == 0 {
                        ftyp = self.ck_case_input_type(typ, &f.value);
                    }
                    fields.push(Field::new(f.name.clone(), ftyp));
                }
                self.sctx.lookup_type_record(fields).unwrap_or(Type::ANY)
            }
            _ => self.ck_expr(typ, input),
        }
    }

    /// matchType returns the type of a match expression.
    pub fn ck_match_type(
        &mut self,
        input: &Type,
        targets: &[Option<Type>],
        types: &[Type],
        has_else: bool,
    ) -> Type {
        let mut out = types.to_vec();
        let mut exhaustive = !has_unknown(input) && !targets.iter().any(|t| t.is_none());
        let d = defuse(input);
        let members = match cu(&d) {
            Type::Union(u) => u.iter().cloned().collect(),
            _ => vec![d],
        };
        for m in members {
            let matched = targets
                .iter()
                .any(|t| t.as_ref().is_some_and(|t| matches_type(&m, t)));
            if matched {
                continue;
            }
            if is_error_type(&m) || is_missing_type(&m) {
                out.push(m);
                continue;
            }
            exhaustive = false;
        }
        let f = self.ck_fuse(&out);
        if has_else || exhaustive {
            return f;
        }
        self.ck_or_none(&f)
    }
}

fn pick_rec(typ: &Type) -> Option<(Vec<Type>, usize)> {
    match deoption(&cu(typ)) {
        t @ Type::Record(_) => Some((vec![t], 0)),
        Type::Union(u) => {
            let types: Vec<Type> = u.iter().cloned().collect();
            let k = types
                .iter()
                .position(|t| matches!(cu(t), Type::Record(_)))?;
            Some((types, k))
        }
        _ => None,
    }
}

#[allow(dead_code)]
fn unused() {
    let _ = union_members;
}
