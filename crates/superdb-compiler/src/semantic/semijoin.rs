//! Rewriting a filter on the row a ref refers to as a semi-join.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use superdb::{Primitive, Type, TypeRef, Value};
use superdb_dag::{Chain, ChainElem, Uuid};
use superdb_runtime::expr::predicatewalk::hashable;

use super::Translator;
use super::compare::eq_expr;
use super::functions::is_volatile;
use super::projection::expr_walk;
use super::sem::{self, Expr};

/// The most calls of user-defined functions in a test of a row.  Each
/// function body is compiled once for each call, so functions that each call
/// another twice take exponentially long to compile.
const MAX_CALLS: u64 = 100;

/// The conjuncts of a run of filters that test the row of the same ref.
struct Group {
    ref_: Expr,
    typ: Arc<TypeRef>,
    /// The conjuncts' positions in the run.
    members: Vec<usize>,
}

impl Translator {
    /// Rewrites the conjuncts of the filters that end `seq`, whose inputs
    /// have types `in_types`, that test the row a ref refers to, as in
    /// `where p(deref(r))`, into a semi-join of the ref with the keys of the
    /// rows of its table for which the test is true, as in
    ///
    /// ```text
    /// where r in [from table | where p(this) | values key]
    /// ```
    ///
    /// The subquery runs once, with its filter pushed into the scan, and
    /// `in` searches its result with a hash set, so the rows of the refs
    /// aren't looked up one at a time.  When more than one row has a key,
    /// the result is undefined, as `deref`'s is.  The tests of one ref in
    /// a run of filters make one semi-join, in place of the first of them,
    /// since each scans the table and holds a hash set of its keys.
    ///
    /// The semi-join takes effect only if the query writes no rows into the
    /// table (see [`sem::SemiJoinExpr`]).
    pub(super) fn semi_join(&mut self, seq: &mut sem::Seq, in_types: &[Type]) {
        let start = seq.len().saturating_sub(in_types.len());
        let mut conjuncts = Vec::new();
        // The end of each filter's conjuncts.
        let mut ends = Vec::new();
        for op in &seq[start..] {
            let sem::Op::Filter(f) = op else {
                return;
            };
            split_and(&f.expr, &mut conjuncts);
            ends.push(conjuncts.len());
        }
        if !conjuncts.iter().any(|c| any_expr(c, &mut is_deref)) {
            return;
        }
        let groups = self.semi_join_groups(&conjuncts, &ends, in_types);
        let mut out: Vec<Option<Expr>> = conjuncts.iter().map(|c| Some((*c).clone())).collect();
        let mut changed = false;
        for g in groups {
            let pred = and_all(g.members.iter().map(|&k| conjuncts[k].clone())).expect("a member");
            let Some(join) = self.semi_join_expr(pred, g.ref_, &g.typ) else {
                continue;
            };
            for &k in &g.members {
                out[k] = None;
            }
            out[g.members[0]] = Some(join);
            changed = true;
        }
        if !changed {
            return;
        }
        let mut out = out.into_iter();
        let mut begin = 0;
        for (op, end) in seq.split_off(start).into_iter().zip(ends) {
            if let Some(e) = and_all(out.by_ref().take(end - begin).flatten()) {
                seq.push(sem::new_filter(op.node(), e));
            }
            begin = end;
        }
    }

    /// Groups the candidates among `conjuncts` by the ref they test.  Each
    /// of `ends` is the end of the conjuncts of a filter whose input has the
    /// type at the same position of `in_types`.
    fn semi_join_groups(
        &mut self,
        conjuncts: &[&Expr],
        ends: &[usize],
        in_types: &[Type],
    ) -> Vec<Group> {
        let mut groups: Vec<Group> = Vec::new();
        // Any type error in the filters has been reported.
        self.push_errs();
        let mut begin = 0;
        for (&end, in_type) in ends.iter().zip(in_types) {
            let mut typ = in_type.clone();
            for (k, c) in conjuncts.iter().enumerate().take(end).skip(begin) {
                if let Some(ref_) = self.deref_arg(c)
                    && let Type::Ref(ref_type) = unnamed(&self.ck_expr(&typ, &ref_))
                {
                    match groups
                        .iter_mut()
                        .find(|g| g.typ == *ref_type && eq_expr(&g.ref_, &ref_))
                    {
                        Some(g) => g.members.push(k),
                        None => groups.push(Group {
                            ref_,
                            typ: ref_type.clone(),
                            members: vec![k],
                        }),
                    }
                }
                typ = self.ck_narrow_and(&typ, c);
            }
            begin = end;
        }
        self.pop_errs();
        groups
    }

    /// The argument of the derefs in conjunct `e` if they all have the same
    /// one and `e` is a function of the row alone.
    fn deref_arg(&self, e: &Expr) -> Option<Expr> {
        let mut arg: Option<Expr> = None;
        let mut same = true;
        any_expr(e, &mut |e| {
            if let Expr::Call(call) = e
                && is_deref(e)
            {
                match &arg {
                    None => arg = Some(call.args[0].clone()),
                    Some(arg) => same = same && eq_expr(arg, &call.args[0]),
                }
            }
            false
        });
        let arg = arg.filter(|_| same)?;
        if !self.is_pure(&arg) {
            return None;
        }
        // With its derefs gone, nothing in e may depend on the input or on
        // when it's evaluated.
        let on_row = on_row(e);
        if !self.is_pure(&on_row) || self.reads_error(&on_row, &mut HashSet::new()) {
            return None;
        }
        let none = self.semi_join_literal(e, &Value::None, &Type::NONE);
        let depends = any_expr(&replace_calls(e, &none, &none), &mut |e| {
            matches!(e, Expr::This(_))
        });
        (!depends).then_some(arg)
    }

    /// Whether `e` has the same value wherever and whenever it's evaluated
    /// on the same `this`, as far as can be told, and takes few enough calls
    /// that evaluating it on a sample error, or on a row that no ref refers
    /// to, can't take too long.
    fn is_pure(&self, e: &Expr) -> bool {
        self.pure_calls(e, &mut HashMap::new())
            .is_some_and(|n| n <= MAX_CALLS)
    }

    /// The number of calls of user-defined functions in `e`, including those
    /// in the bodies of the functions, or `None` if `e` may not be pure: it
    /// has a subquery, a function passed to another, or a call to a volatile
    /// function (which includes `deref`) or a recursive one, directly or in
    /// the body of a function.  `funcs` holds the number for the body of
    /// each function seen so far, which is `None` for one that calls itself.
    fn pure_calls(&self, e: &Expr, funcs: &mut HashMap<String, Option<u64>>) -> Option<u64> {
        let mut calls: u64 = 0;
        let impure = any_expr(e, &mut |e| match e {
            Expr::AggFunc(_)
            | Expr::AggRef(_)
            | Expr::Bad(_)
            | Expr::FuncRef(_)
            | Expr::MapCall(_)
            | Expr::SemiJoin(_)
            | Expr::Subquery(_) => true,
            Expr::Call(call) if is_volatile(&call.tag) => true,
            Expr::Call(call) => {
                let Some(f) = self.resolver.funcs.get(&call.tag) else {
                    return false;
                };
                let body = match funcs.get(&call.tag) {
                    Some(n) => *n,
                    None => {
                        funcs.insert(call.tag.clone(), None);
                        // A function whose body is still being translated
                        // has none.
                        let n = f.body.as_ref().and_then(|b| self.pure_calls(b, funcs));
                        funcs.insert(call.tag.clone(), n);
                        n
                    }
                };
                match body {
                    Some(n) => calls = calls.saturating_add(n).saturating_add(1),
                    None => return true,
                }
                false
            }
            _ => false,
        });
        (!impure).then_some(calls)
    }

    /// Whether `e`, a function of `this`, may tell one error from another.
    /// Then what it is for a ref whose key isn't in the table, or for an
    /// error in place of a ref, can't be known from its value for a sample
    /// error.
    fn reads_error(&self, e: &Expr, seen: &mut HashSet<String>) -> bool {
        any_expr(e, &mut |e| match e {
            Expr::Match(_) | Expr::TypeAssert(_) => true,
            // An error in a container is a value like any other.
            Expr::Array(_) | Expr::Map(_) | Expr::Record(_) | Expr::Set(_) => {
                any_expr(e, &mut |e| matches!(e, Expr::This(_)))
            }
            Expr::Call(call) => {
                matches!(call.tag.as_str(), "is" | "supertypeof" | "typeof" | "under")
                    || self.resolver.funcs.get(&call.tag).is_some_and(|f| {
                        seen.insert(call.tag.clone())
                            && f.body.as_ref().is_none_or(|b| self.reads_error(b, seen))
                    })
            }
            _ => false,
        })
    }

    /// The semi-join for `pred`, a function of the row of `ref_` alone, or
    /// `None` if there's no equivalent one.
    fn semi_join_expr(&mut self, pred: Expr, ref_: Expr, typ: &Arc<TypeRef>) -> Option<Expr> {
        let key_type = typ.1.under();
        // Without a hash set, in would search all of the keys for each ref,
        // and would match keys that deref doesn't (e.g., 0.0 and -0.0).
        if !hashable(key_type) {
            return None;
        }
        // The subquery finds no row for a ref whose key isn't in the table,
        // which deref makes none and resolve an error; for a null, which a
        // ref type doesn't rule out; or for an error in place of a ref.
        let n = pred.node();
        let none = self.semi_join_literal(&pred, &Value::None, &Type::NONE);
        let null = self.semi_join_literal(&pred, &Value::Null, &Type::NULL);
        let error = sem::new_string_error(n, "no row");
        for (deref, resolve) in [(&none, &error), (&null, &null), (&error, &error)] {
            if !self.is_never_true(&replace_calls(&pred, deref, resolve)) {
                return None;
            }
        }
        let table = Uuid(typ.0);
        let key_path = self.env.table_key(table)?;
        let commit = self.commit_object(table, "main").ok()?;
        let row_type = self.env.table_type(&self.sctx, table, commit).ok()??;
        let table_key_type = key_type_of(&row_type, &key_path)?;
        let mut key = sem::new_this(n, sem::new_chain(&key_path));
        let mut filter = on_row(&pred);
        if table_key_type.under() != key_type {
            // A ref matches only keys whose underlying type is its key's,
            // where in would match, e.g., 1 and 1::int32.
            let mut types = Vec::new();
            leaf_types(&table_key_type, &mut types)?;
            types.retain(|t| t.under() == key_type);
            if types.is_empty() {
                types.push(key_type.clone());
            }
            let is_key_type = types
                .into_iter()
                .map(|t| {
                    let t = self.semi_join_literal(&pred, &Value::Type(t), &Type::TYPE);
                    let defused = sem::new_call(n, "defuse", vec![key.clone()]);
                    sem::new_binary(n, "==", sem::new_call(n, "typeof", vec![defused]), t)
                })
                .reduce(|a, b| sem::new_binary(n, "or", a, b))
                .expect("a type");
            filter = sem::new_binary(n, "and", is_key_type, filter);
            // The hash set needs all of the keys to have one type.
            key = sem::new_cast(n, key, key_type, Some(&self.defs));
        }
        let body = vec![
            sem::Op::TableScan(sem::TableScan {
                node: n,
                id: table,
                commit,
                typ: Some(row_type),
            }),
            sem::new_filter(n, filter),
            sem::new_values(n, vec![key]),
        ];
        let keys = Expr::Subquery(sem::SubqueryExpr {
            node: n,
            array: true,
            materialized: true,
            sql: false,
            body: self.subquery_materialized_scan(n, false, body, Some(key_type.clone())),
        });
        self.semi_join_commits.insert(table, commit);
        Some(Expr::SemiJoin(sem::SemiJoinExpr {
            node: n,
            table,
            join: Box::new(sem::new_binary(n, "in", ref_.clone(), keys)),
            ref_: Box::new(ref_),
            pred: Box::new(pred),
        }))
    }

    /// Whether the constant expression `e` can be evaluated and isn't true.
    fn is_never_true(&mut self, e: &Expr) -> bool {
        self.try_eval(e).is_some_and(|v| {
            let mut v = &v.val;
            while let Value::Named(_, x)
            | Value::Union(_, x)
            | Value::Super(_, x, _)
            | Value::Option(_, Some(x)) = v
            {
                v = x;
            }
            !matches!(v, Value::Bool(true))
        })
    }

    fn semi_join_literal(&self, at: &Expr, val: &Value, typ: &Type) -> Expr {
        sem::new_literal(at.node(), val, typ, Some(&self.defs))
    }
}

/// Whether `e` is a call to `deref` or `resolve`, both of which give the row
/// of a ref.
fn is_deref(e: &Expr) -> bool {
    matches!(e, Expr::Call(call) if matches!(call.tag.as_str(), "deref" | "resolve"))
}

/// `e`, a function of the row of a ref, as a function of `this`.  A field
/// of the row becomes a path, as in a filter written on the table, so that
/// the scan can prune on it and read only the fields it needs.
fn on_row(e: &Expr) -> Expr {
    expr_walk(e.clone(), &mut |e| match row_path(&e) {
        Some(chain) => (sem::new_this(e.node(), chain), true),
        None => (e, false),
    })
}

/// The path that `e` accesses in the row of a ref, if that's what it is.
fn row_path(e: &Expr) -> Option<Chain> {
    let mut chain = Vec::new();
    let mut e = e;
    while let Expr::Dot(dot) = e {
        chain.push(ChainElem {
            id: dot.rhs.clone(),
            noneish: dot.noneish,
            nullish: dot.nullish,
        });
        e = &dot.lhs;
    }
    chain.reverse();
    is_deref(e).then_some(chain)
}

/// `e` with each `deref` replaced by `deref` and each `resolve` by `resolve`.
fn replace_calls(e: &Expr, deref: &Expr, resolve: &Expr) -> Expr {
    expr_walk(e.clone(), &mut |e| match &e {
        Expr::Call(call) if call.tag == "deref" => (deref.clone(), true),
        Expr::Call(call) if call.tag == "resolve" => (resolve.clone(), true),
        _ => (e, false),
    })
}

/// Whether `test` is true for `e` or any expression in it.
fn any_expr(e: &Expr, test: &mut dyn FnMut(&Expr) -> bool) -> bool {
    let mut found = false;
    expr_walk(e.clone(), &mut |e| {
        found = found || test(&e);
        (e, found)
    });
    found
}

fn split_and<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    match e {
        Expr::Binary(b) if b.op.eq_ignore_ascii_case("and") => super::grow(|| {
            split_and(&b.lhs, out);
            split_and(&b.rhs, out);
        }),
        e => out.push(e),
    }
}

fn and_all(conjuncts: impl Iterator<Item = Expr>) -> Option<Expr> {
    conjuncts.reduce(|a, b| sem::new_binary(a.node(), "and", a, b))
}

fn unnamed(typ: &Type) -> &Type {
    let mut typ = typ;
    while let Type::Named(n) = typ {
        typ = n.inner();
    }
    typ
}

/// The type of the key at `path` in rows of type `row_type`, or `None` if
/// a value on the way to it may not be a record.  A path in a scan goes
/// through unions, options, super types and maps too, but a lookup, which
/// `deref` does, finds only keys in records.
fn key_type_of(row_type: &Type, path: &[String]) -> Option<Type> {
    let mut typ = row_type;
    for name in path {
        let Type::Record(rec) = unnamed(typ) else {
            return None;
        };
        typ = &rec.iter().find(|f| &f.name == name)?.ty;
    }
    Some(typ.clone())
}

/// Adds to `out` the types that a key of type `typ` may have, with unions
/// and super types taken apart, or returns `None` if that isn't known.
/// A lookup finds no row whose key is an option or an error, so those
/// types are left out.
fn leaf_types(typ: &Type, out: &mut Vec<Type>) -> Option<()> {
    match typ {
        Type::Union(u) => {
            for t in u.iter() {
                leaf_types(t, out)?;
            }
        }
        Type::Super(t) => leaf_types(t, out)?,
        Type::Option(_) | Type::Error(_) => {}
        Type::Primitive(Primitive::Any | Primitive::All) => return None,
        t if matches!(t.under(), Type::Union(_) | Type::Super(_) | Type::Option(_)) => {
            return None;
        }
        t => {
            if !out.contains(t) {
                out.push(t.clone());
            }
        }
    }
    Some(())
}
