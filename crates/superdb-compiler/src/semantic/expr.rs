//! Translating expressions.
//!
//! Go: `compiler/semantic/expr.go`.

use std::collections::HashMap;

use superdb::{Field, Type, Value};

use super::astloc::Located;
use super::checker::{ErrList, PathType, has_string, has_unknown, is_none_type};
use super::coerce::Wrapped;
use super::resolver::is_builtin;
use super::schema::RelScope;
use super::scope::{Entry, quote};
use super::sem::{self, Node};
use super::{Translator, bad_type, functions};
use crate::ast::{self, Loc};
use superdb_dag::Uuid;

/// The largest number of rounds `iterate` may be given.
pub const ITERATE_MAX_ROUNDS: i64 = 1_000_000;

/// Whether `typ` is an integer type (signed or unsigned).
fn is_integer_type(typ: &Type) -> bool {
    super::coerce::is_integer(typ.under().id())
}

impl Translator {
    pub fn expr(&mut self, e: &ast::Expr, in_type: &Type) -> (sem::Expr, Type) {
        super::grow(|| self.expr_inner(e, in_type))
    }

    fn expr_inner(&mut self, e: &ast::Expr, in_type: &Type) -> (sem::Expr, Type) {
        match e {
            ast::Expr::AggFuncExpr(e) => {
                let (expr, _) = self.expr_nullable(e.expr.as_ref(), in_type);
                let name_lower = e.name.to_lowercase();
                if expr.is_none() && name_lower != "count" {
                    self.error(e.loc, format!("aggregator '{}' requires argument", e.name));
                    return (sem::Expr::bad(), bad_type());
                }
                self.agg_func(
                    e.loc,
                    &name_lower,
                    e.expr.as_ref(),
                    &e.params,
                    e.filter.as_ref(),
                    e.distinct,
                    in_type,
                )
            }
            ast::Expr::ArrayExpr(e) => {
                let (elems, elems_type) = self.array_elems(&e.elems, in_type);
                if let Some(subquery) = array_subquery(&elems) {
                    return (sem::Expr::Subquery(subquery), self.unknown()); //XXX TBD
                }
                let typ = self.sctx.lookup_type_array(&elems_type);
                (sem::Expr::Array(sem::ArrayExpr { node: e.loc, elems }), typ)
            }
            ast::Expr::BinaryExpr(e) => self.binary_expr(e, in_type),
            ast::Expr::BetweenExpr(e) => {
                let (val, val_type) = self.expr(&e.expr, in_type);
                let (lower, lower_type) = self.expr(&e.lower, in_type);
                let (upper, upper_type) = self.expr(&e.upper, in_type);
                let expr = sem::Expr::Binary(sem::BinaryExpr {
                    node: e.loc,
                    op: "and".into(),
                    lhs: Box::new(sem::Expr::Binary(sem::BinaryExpr {
                        node: e.lower.loc(),
                        op: ">=".into(),
                        lhs: Box::new(val.clone()),
                        rhs: Box::new(lower),
                    })),
                    rhs: Box::new(sem::Expr::Binary(sem::BinaryExpr {
                        node: e.upper.loc(),
                        op: "<=".into(),
                        lhs: Box::new(val),
                        rhs: Box::new(upper),
                    })),
                });
                self.ck_comparison(">=", e.lower.loc(), &val_type, &lower_type);
                self.ck_comparison("<=", e.upper.loc(), &val_type, &upper_type);
                if e.not {
                    return (sem::new_unary(e.loc, "!", expr), Type::BOOL);
                }
                (expr, Type::BOOL)
            }
            ast::Expr::CaseExpr(e) => self.sem_case_expr(e, in_type),
            ast::Expr::CondExpr(e) => {
                let mut errlocs: Vec<ErrList> = Vec::new();
                let (cond, cond_type) = self.expr(&e.cond, in_type);
                self.ck_boolean(e.cond.loc(), &cond_type);
                self.push_errs();
                let narrowed = self.ck_narrow(in_type, &cond);
                let (then_expr, then_type) = self.expr(&e.then, &narrowed);
                let errs = self.pop_errs();
                if !errs.is_empty() {
                    errlocs.push(errs);
                }
                // Go's CondExpr.Else is never nil in the AST.
                self.push_errs();
                let (else_expr, else_type) = self.expr(&e.else_, in_type);
                let errs = self.pop_errs();
                if !errs.is_empty() {
                    errlocs.push(errs);
                }
                if errlocs.len() == 2 {
                    for errs in errlocs {
                        self.keep_errs(errs);
                    }
                }
                let typ = self.ck_fuse(&[then_type, else_type]);
                (
                    sem::Expr::Cond(sem::CondExpr {
                        node: e.loc,
                        cond: Box::new(cond),
                        then: Box::new(then_expr),
                        else_: Some(Box::new(else_expr)),
                    }),
                    typ,
                )
            }
            ast::Expr::CallExpr(e) => self.sem_call(e, in_type),
            ast::Expr::CastExpr(e) => {
                let (expr, expr_type) = self.expr(&e.expr, in_type);
                if let ast::Type::DateTypeHack(_) = &e.typ {
                    // cast to time then bucket by 1d as a workaround for not currently
                    // supporting a "date" type.
                    let cast =
                        sem::new_cast(e.expr.loc(), expr, &Type::TIMESTAMP, Some(&self.defs));
                    return (
                        sem::new_call(
                            e.loc,
                            "bucket",
                            vec![
                                cast,
                                sem::Expr::Primitive(sem::PrimitiveExpr {
                                    node: e.loc,
                                    value: "1d".into(),
                                }),
                            ],
                        ),
                        Type::TIMESTAMP,
                    );
                }
                let (type_val, _) = self.sem_type(&e.typ);
                // XXX We don't yet check that the expr type is cast-able to the type.
                let typ = self.ck_cast_type(&expr_type, &type_val);
                (sem::new_call(e.loc, "cast", vec![expr, type_val]), typ)
            }
            ast::Expr::ExtractExpr(e) => self.sem_extract_expr(e.loc, &e.part, &e.expr, in_type),
            ast::Expr::DoubleQuoteExpr(e) => self.double_quote_expr(e, in_type),
            ast::Expr::ExistsExpr(e) => {
                let (q, _) = self.subquery_expr(e.loc, true, false, &e.body, in_type);
                (
                    sem::new_binary(
                        e.loc,
                        ">",
                        sem::new_call(e.loc, "len", vec![sem::Expr::Subquery(q)]),
                        sem::new_literal(e.loc, &Value::Int64(0), &Type::INT64, Some(&self.defs)),
                    ),
                    Type::BOOL,
                )
            }
            ast::Expr::FStringExpr(e) => self.fstring_expr(e, in_type),
            ast::Expr::FuncNameExpr(e) => {
                // We get here for &refs that are in a call expression.
                let mut id = e.name.clone();
                if let Ok(bound) = self.lookup_func_decl_or_param(&id)
                    && !bound.is_empty()
                {
                    id = bound;
                }
                (
                    sem::Expr::FuncRef(sem::FuncRef { node: e.loc, id }),
                    self.unknown(),
                )
            }
            ast::Expr::GlobExpr(e) => (
                sem::Expr::RegexpSearch(sem::RegexpSearchExpr {
                    node: e.loc,
                    pattern: functions::reglob(&e.pattern),
                    expr: Box::new(sem::new_this(e.loc, Vec::new())),
                }),
                Type::BOOL,
            ),
            ast::Expr::IDExpr(e) => self.id_expr(e, false, in_type),
            ast::Expr::IndexExpr(e) => {
                let (container, container_type) = self.expr(&e.expr, in_type);
                let (index, index_type) = self.expr(&e.index, in_type);
                // If expr is a path and index is a string, then just extend the path.
                if let Some(path) = self.is_index_of_this(&container, &index) {
                    let typ = self.ck_this_expr(e.loc, &path, in_type);
                    return (sem::Expr::This(path), typ);
                }
                let (out_type, _) =
                    self.ck_index_of(e.expr.loc(), e.index.loc(), &container_type, &index_type);
                (
                    sem::Expr::Index(sem::IndexExpr {
                        node: e.loc,
                        expr: Box::new(container),
                        index: Box::new(index),
                        base1: self.index_base() == 1,
                    }),
                    out_type,
                )
            }
            ast::Expr::MatchExpr(e) => self.match_expr(e, in_type),
            ast::Expr::TypeAssertExpr(e) => {
                let (expr, expr_type) = self.expr(&e.expr, in_type);
                let (typ, _) = self.sem_type(&e.typ);
                let out_type = self.ck_type_assert(&expr_type, &typ);
                (
                    sem::Expr::TypeAssert(sem::TypeAssertExpr {
                        node: e.loc,
                        expr: Box::new(expr),
                        typ: Box::new(typ),
                    }),
                    out_type,
                )
            }
            ast::Expr::IsNullExpr(e) => {
                let (expr, _) = self.expr(&e.expr, in_type);
                let mut out = sem::Expr::IsNull(sem::IsNullExpr {
                    node: e.loc,
                    expr: Box::new(expr),
                });
                if e.not {
                    out = sem::new_unary(e.loc, "!", out);
                }
                (out, Type::BOOL)
            }
            ast::Expr::LambdaExpr(e) => {
                self.check_lambda_params(e);
                let id = self
                    .resolver
                    .new_func_decl("lambda", e.clone(), self.scope.clone());
                (
                    sem::Expr::FuncRef(sem::FuncRef { node: e.loc, id }),
                    self.unknown(),
                )
            }
            ast::Expr::MapExpr(e) => {
                let mut entries = Vec::new();
                let mut key_types = Vec::new();
                let mut val_types = Vec::new();
                for entry in &e.entries {
                    let (key, key_type) = self.expr(&entry.key, in_type);
                    self.ck_result(entry.key.loc(), &key_type);
                    let (val, val_type) = self.expr(&entry.value, in_type);
                    self.ck_result(entry.value.loc(), &val_type);
                    entries.push(sem::Entry { key, value: val });
                    key_types.push(key_type);
                    val_types.push(val_type);
                }
                let kt = self.ck_fuse(&key_types);
                let vt = self.ck_fuse(&val_types);
                let typ = self.sctx.lookup_type_map(&kt, &vt);
                (
                    sem::Expr::Map(sem::MapExpr {
                        node: e.loc,
                        entries,
                    }),
                    typ,
                )
            }
            ast::Expr::Primitive(e) => match superdb::sup::parse_primitive(&e.typ, &e.text) {
                Err(err) => {
                    self.error(e.loc, err.to_string());
                    (sem::Expr::bad(), self.unknown())
                }
                Ok(val) => {
                    let typ = primitive_type(&e.typ);
                    (
                        sem::Expr::Primitive(sem::PrimitiveExpr {
                            node: e.loc,
                            value: superdb::sup::format_value(&val),
                        }),
                        typ,
                    )
                }
            },
            ast::Expr::SubqueryExpr(e) => {
                let (q, typ) = self.subquery_expr(e.loc, e.array, e.materialized, &e.body, in_type);
                (sem::Expr::Subquery(q), typ)
            }
            ast::Expr::RecordExpr(e) => self.record_expr(e, in_type),
            ast::Expr::RegexpExpr(e) => (
                sem::Expr::RegexpSearch(sem::RegexpSearchExpr {
                    node: e.loc,
                    pattern: e.pattern.clone(),
                    expr: Box::new(sem::new_this(e.loc, Vec::new())),
                }),
                Type::BOOL,
            ),
            ast::Expr::SetExpr(e) => {
                let (elems, elems_type) = self.array_elems(&e.elems, in_type);
                let typ = self.sctx.lookup_type_set(&elems_type);
                (sem::Expr::Set(sem::SetExpr { node: e.loc, elems }), typ)
            }
            ast::Expr::SliceExpr(e) => {
                let (container, container_type) = self.expr(&e.expr, in_type);
                let (from, from_type) = self.expr_nullable(e.from.as_ref(), in_type);
                let (to, to_type) = self.expr_nullable(e.to.as_ref(), in_type);
                if let Some(f) = &e.from {
                    self.ck_integer(f.loc(), &from_type);
                }
                if let Some(t) = &e.to {
                    self.ck_integer(t.loc(), &to_type);
                }
                self.ck_sliceable(e.expr.loc(), &container_type);
                (
                    sem::Expr::Slice(sem::SliceExpr {
                        node: e.loc,
                        expr: Box::new(container),
                        from: from.map(Box::new),
                        to: to.map(Box::new),
                        base1: self.index_base() == 1,
                    }),
                    container_type,
                )
            }
            ast::Expr::SQLTimeExpr(e) => {
                if e.value.typ != "string" {
                    self.error(e.value.loc, "value must be a string literal");
                    return (sem::Expr::bad(), self.unknown());
                }
                match functions::date_parse_any(&e.value.text) {
                    Err(err) => {
                        self.error(e.value.loc, err);
                        (sem::Expr::bad(), self.unknown())
                    }
                    Ok(mut ts) => {
                        if e.typ == "date" {
                            const DAY: i64 = 86_400_000_000_000;
                            ts -= ts.rem_euclid(DAY);
                        }
                        (
                            sem::new_literal(
                                e.loc,
                                &Value::Timestamp(ts),
                                &Type::TIMESTAMP,
                                Some(&self.defs),
                            ),
                            Type::TIMESTAMP,
                        )
                    }
                }
            }
            ast::Expr::SearchTermExpr(e) => {
                let val = match &e.value {
                    ast::Value::Primitive(term) => {
                        match superdb::sup::parse_primitive(&term.typ, &term.text) {
                            Err(err) => {
                                self.error(e.loc, err.to_string());
                                return (sem::Expr::bad(), self.unknown());
                            }
                            Ok(v) => superdb::sup::format_value(&v),
                        }
                    }
                    ast::Value::DoubleQuoteExpr(term) => {
                        match superdb::sup::parse_primitive("string", &term.text) {
                            Err(err) => {
                                self.error(e.loc, err.to_string());
                                return (sem::Expr::bad(), self.unknown());
                            }
                            Ok(v) => superdb::sup::format_value(&v),
                        }
                    }
                    ast::Value::TypeValue(term) => {
                        let (te, typ) = self.sem_type(&term.value);
                        let sem::Expr::Type(type_expr) = &te else {
                            return (te, typ);
                        };
                        let t = self.defs.lookup_type(type_expr.id).expect("type in defs");
                        format!("<{}>", superdb::sup::format_type(&t))
                    }
                    _ => panic!("unexpected term value"),
                };
                (
                    sem::Expr::SearchTerm(sem::SearchTermExpr {
                        node: e.loc,
                        text: e.text.clone(),
                        value: val,
                        expr: Box::new(sem::new_this(e.loc, Vec::new())),
                    }),
                    Type::BOOL,
                )
            }
            ast::Expr::SubstringExpr(e) => self.substring_expr(e, in_type),
            ast::Expr::TupleExpr(e) => {
                let mut elems = Vec::new();
                let mut fields = Vec::new();
                for (colno, elem) in e.elems.iter().enumerate() {
                    let (x, typ) = self.expr(elem, in_type);
                    let name = format!("column{}", colno + 1);
                    elems.push(sem::RecordElem::Field(sem::FieldElem {
                        node: elem.loc(),
                        name: name.clone(),
                        value: x,
                    }));
                    fields.push(Field::new(name, typ));
                }
                let typ = self.sctx.must_lookup_type_record(fields);
                (
                    sem::Expr::Record(sem::RecordExpr { node: e.loc, elems }),
                    typ,
                )
            }
            ast::Expr::TypeValue(e) => self.sem_type(&e.value),
            ast::Expr::UnaryExpr(e) => {
                let (operand, mut typ) = self.expr(&e.operand, in_type);
                if e.op == "+" {
                    return (operand, typ);
                }
                match e.op.as_str() {
                    "-" => typ = self.ck_negate(e.operand.loc(), &typ),
                    "!" => {
                        self.ck_boolean(e.loc, &typ);
                        typ = Type::BOOL;
                    }
                    _ => {}
                }
                (sem::new_unary(e.loc, &e.op, operand), typ)
            }
            ast::Expr::StarExpr(_) | ast::Expr::SQLAsExpr(_) => {
                panic!("semantic analysis: unexpected expression in AST")
            }
        }
    }

    fn record_expr(&mut self, e: &ast::RecordExpr, in_type: &Type) -> (sem::Expr, Type) {
        let mut fields = std::collections::HashSet::new();
        let mut out = Vec::new();
        let mut types = Vec::new();
        for elem in &e.elems {
            match elem {
                ast::RecordElem::FieldElem(elem) => {
                    let name = elem.name.text.clone();
                    if fields.contains(&name) {
                        self.error(
                            elem.loc,
                            format!("record expression: duplicate field: {}", quote(&name)),
                        );
                        continue;
                    }
                    fields.insert(name.clone());
                    let (mut x, mut typ) = self.expr(&elem.value, in_type);
                    self.ck_result(elem.value.loc(), &typ);
                    if elem.opt {
                        x = sem::Expr::Call(sem::CallExpr {
                            node: elem.value.loc(),
                            tag: "some".into(),
                            args: vec![x],
                        });
                        typ = self.ck_some_type(&typ);
                    }
                    out.push(sem::RecordElem::Field(sem::FieldElem {
                        node: elem.loc,
                        name,
                        value: x,
                    }));
                    types.push(typ);
                }
                ast::RecordElem::SpreadElem(elem) => {
                    let (x, typ) = self.expr(&elem.expr, in_type);
                    out.push(sem::RecordElem::Spread(sem::SpreadElem {
                        node: elem.loc,
                        expr: x,
                    }));
                    types.push(typ);
                }
                ast::RecordElem::ExprElem(elem) => {
                    let (mut x, mut typ) = self.expr(&elem.expr, in_type);
                    self.ck_result(elem.expr.loc(), &typ);
                    if elem.opt {
                        x = sem::Expr::Call(sem::CallExpr {
                            node: elem.expr.loc(),
                            tag: "some".into(),
                            args: vec![x],
                        });
                        typ = self.ck_some_type(&typ);
                    }
                    let name = derive_name_from_expr(&elem.expr);
                    if fields.contains(&name) {
                        self.error(
                            elem.loc,
                            format!("record expression: duplicate field: {}", quote(&name)),
                        );
                        continue;
                    }
                    fields.insert(name.clone());
                    out.push(sem::RecordElem::Field(sem::FieldElem {
                        node: sem::NONE,
                        name,
                        value: x,
                    }));
                    types.push(typ);
                }
            }
        }
        let typ = self.ck_form_record_elems(&out, &types);
        (
            sem::Expr::Record(sem::RecordExpr {
                node: e.loc,
                elems: out,
            }),
            typ,
        )
    }

    fn substring_expr(&mut self, e: &ast::SubstringExpr, in_type: &Type) -> (sem::Expr, Type) {
        let (expr, expr_type) = self.expr(&e.expr, in_type);
        if e.from.is_none() && e.for_.is_none() {
            self.error(e.loc, "FROM or FOR must be set");
            return (sem::Expr::bad(), self.unknown());
        }
        if !has_string(&expr_type) {
            self.error(e.expr.loc(), "expected type string");
        }
        let under = sem::new_call(e.loc, "under", vec![expr.clone()]);
        let is = sem::new_call(
            e.loc,
            "is",
            vec![
                under,
                sem::Expr::Primitive(sem::PrimitiveExpr {
                    node: e.expr.loc(),
                    value: "<string>".into(),
                }),
            ],
        );
        let index_base = self.index_base();
        let (from, from_type) = self.expr_nullable(e.from.as_ref(), in_type);
        if let Some(f) = &e.from {
            self.ck_integer(f.loc(), &from_type);
        }
        let mut slice = sem::SliceExpr {
            node: e.loc,
            expr: Box::new(expr.clone()),
            from: from.map(Box::new),
            to: None,
            base1: index_base == 1,
        };
        if let Some(for_) = &e.for_ {
            let (to, to_type) = self.expr(for_, in_type);
            self.ck_integer(for_.loc(), &to_type);
            slice.to = Some(Box::new(match &slice.from {
                Some(f) => sem::new_binary(e.loc, "+", (**f).clone(), to),
                None => sem::new_binary(
                    e.loc,
                    "+",
                    to,
                    sem::new_literal(
                        e.loc,
                        &Value::Int64(index_base),
                        &Type::INT64,
                        Some(&self.defs),
                    ),
                ),
            }));
        }
        let serr = sem::new_structured_error(e.loc, "SUBSTRING: string value required", expr);
        (
            sem::Expr::Cond(sem::CondExpr {
                node: e.loc,
                cond: Box::new(is),
                then: Box::new(sem::Expr::Slice(slice)),
                else_: Some(Box::new(serr)),
            }),
            Type::STRING,
        )
    }

    fn dot(&mut self, e: &ast::BinaryExpr, nullish: bool, in_type: &Type) -> (sem::Expr, Type) {
        let ast::Expr::IDExpr(id) = &e.rhs else {
            self.error(e.loc, "RHS of dot operator is not an identifier");
            return (sem::Expr::bad(), bad_type());
        };
        if let ast::Expr::IDExpr(lhs) = &e.lhs {
            // Check for plain-ID this (not double quoted) and resolve accordingly.
            if lhs.id.name == "this" && self.sql_scope().is_some() {
                let (this, typ) = self.resolve_this(lhs.id.loc, in_type);
                return self.deref(e.loc, this, id, nullish, &typ);
            }
            return self.dotted_base_case(e.loc, lhs, id, nullish, in_type);
        }
        // Handle SQL double-quoted IDs without checking for this.
        if let ast::Expr::DoubleQuoteExpr(lhs) = &e.lhs
            && self.sql_scope().is_some()
        {
            let lhs_id = ast::IDExpr {
                id: ast::ID {
                    name: lhs.text.clone(),
                    loc: lhs.loc,
                },
            };
            return self.dotted_base_case(e.loc, &lhs_id, id, nullish, in_type);
        }
        let (lhs, typ) = self.expr(&e.lhs, in_type);
        self.deref(e.loc, lhs, id, nullish, &typ)
    }

    fn dotted_base_case(
        &mut self,
        loc: Loc,
        lhs: &ast::IDExpr,
        rhs: &ast::IDExpr,
        nullish: bool,
        in_type: &Type,
    ) -> (sem::Expr, Type) {
        if let Some(out) = self.resolve_named_table(loc, &lhs.id.name, &rhs.id.name, in_type) {
            return out;
        }
        if let Some((e, typ)) = self.id_expand(lhs, false, in_type) {
            return self.deref(loc, e, rhs, nullish, &typ);
        }
        if self.sql_scope().is_some() {
            return self.resolve(loc, &[lhs.id.name.clone(), rhs.id.name.clone()], in_type);
        }
        let (id, typ) = self.id_expr(lhs, false, in_type);
        self.deref(loc, id, rhs, nullish, &typ)
    }

    fn deref(
        &mut self,
        loc: Loc,
        lhs: sem::Expr,
        id: &ast::IDExpr,
        noneish: bool,
        in_type: &Type,
    ) -> (sem::Expr, Type) {
        let mut lhs = lhs;
        if let sem::Expr::This(this) = &mut lhs {
            sem::chain_append(&mut this.chain, &id.id.name, noneish);
            this.node = loc;
            // The appended element inherits nullish from the chain (e.g., c in
            // a.b.c for SQL column a), so type check it the same way.
            let typ = if this.chain[this.chain.len() - 1].nullish {
                self.ck_deref_nullish(id.id.loc, in_type, &id.id.name, noneish)
            } else {
                self.ck_deref(id.id.loc, in_type, &id.id.name, noneish)
            };
            return (lhs, typ);
        }
        let typ = self.ck_deref(id.id.loc, in_type, &id.id.name, noneish);
        (
            sem::Expr::Dot(sem::DotExpr {
                node: loc,
                lhs: Box::new(lhs),
                rhs: id.id.name.clone(),
                noneish,
                nullish: false,
            }),
            typ,
        )
    }

    pub fn id_expr(&mut self, id: &ast::IDExpr, lval: bool, in_type: &Type) -> (sem::Expr, Type) {
        if let Some(out) = self.id_expand(id, lval, in_type) {
            return out;
        }
        if self.sql_scope().is_some() {
            if id.id.name == "this" {
                return self.resolve_this(id.id.loc, in_type);
            }
            return self.resolve(id.id.loc, std::slice::from_ref(&id.id.name), in_type);
        }
        let chain = if id.id.name != "this" {
            sem::new_chain(&[&id.id.name])
        } else {
            Vec::new()
        };
        let this = sem::ThisExpr {
            node: id.id.loc,
            chain,
        };
        let typ = self.ck_this_expr(id.id.loc, &this, in_type);
        (sem::Expr::This(this), typ)
    }

    /// idExpand checks if an identifier binds to something in the symbol table.
    fn id_expand(
        &mut self,
        id: &ast::IDExpr,
        _lval: bool,
        in_type: &Type,
    ) -> Option<(sem::Expr, Type)> {
        if let Some((subquery, typ)) = self.maybe_subquery(id.id.loc, &id.id.name, in_type) {
            return Some((sem::Expr::Subquery(subquery), typ));
        }
        // Go checks here for a funcDef bound to the name, which is never
        // bound in a scope (function declarations are), so the check never
        // fires.
        // Check for user op params which are in the symbol table as sem.Expr.
        self.lookup_expr(id.id.loc, &id.id.name, in_type)
    }

    fn double_quote_expr(&mut self, d: &ast::DoubleQuoteExpr, in_type: &Type) -> (sem::Expr, Type) {
        // Check if there's a SQL scope and treat a double-quoted string
        // as an identifier.
        if self.sql_scope().is_some() {
            if d.text == "this" {
                // Resolve directly here as column so it's not interpreted as this.
                return self.resolve(d.loc, &["this".to_string()], in_type);
            }
            let e = ast::Expr::from(ast::IDExpr {
                id: ast::ID {
                    name: d.text.clone(),
                    loc: d.loc,
                },
            });
            return self.expr(&e, in_type);
        }
        let e = ast::Expr::from(ast::Primitive {
            typ: "string".into(),
            text: d.text.clone(),
            loc: d.loc,
        });
        self.expr(&e, in_type)
    }

    fn regexp(&mut self, b: &ast::BinaryExpr, in_type: &Type) -> Option<(sem::Expr, Type)> {
        if b.op != "~" {
            return None;
        }
        let (rhs, _) = self.expr(&b.rhs, in_type);
        let Some(pattern) = self.must_eval_string(&rhs) else {
            self.error(
                b.rhs.loc(),
                "right-hand side of ~ expression must be a string literal",
            );
            return Some((sem::Expr::bad(), self.unknown()));
        };
        if let Err(err) = functions::compile_regexp(&pattern) {
            self.error(b.rhs.loc(), err);
            return Some((sem::Expr::bad(), self.unknown()));
        }
        let (lhs, lhs_type) = self.expr(&b.lhs, in_type);
        if !has_string(&lhs_type) {
            self.error(
                b.lhs.loc(),
                "left-hand side of ~ expression must be string type",
            );
        }
        Some((
            sem::Expr::RegexpMatch(sem::RegexpMatchExpr {
                node: b.loc,
                pattern,
                expr: Box::new(lhs),
            }),
            Type::BOOL,
        ))
    }

    fn binary_expr(&mut self, e: &ast::BinaryExpr, in_type: &Type) -> (sem::Expr, Type) {
        if let Some(out) = self.regexp(e, in_type) {
            return out;
        }
        let mut op = e.op.to_lowercase();
        if op == "." || op == "?." {
            return self.dot(e, op == "?.", in_type);
        }
        let (lhs, lhs_type) = self.expr(&e.lhs, in_type);
        let mut rhs_in_type = in_type.clone();
        if op == "and" {
            // The right-hand side matters only when the left-hand side is
            // true or null, so it's checked with the type narrowed by the
            // left-hand side (see checker.narrowAnd).
            rhs_in_type = self.ck_narrow_and(in_type, &lhs);
        }
        let (mut rhs, rhs_type) = self.expr(&e.rhs, &rhs_in_type);
        if op == "like" || op == "not like" {
            let Some(s) = self.must_eval_string(&rhs) else {
                self.error(e.rhs.loc(), "non-constant pattern for LIKE not supported");
                return (sem::Expr::bad(), self.unknown());
            };
            self.stringy(e.lhs.loc(), &lhs_type);
            let pattern = functions::like_to_regexp(&s, '\\', false);
            // LIKE tests a string, so it's a match (like ~) and not a search.
            let expr = sem::Expr::RegexpMatch(sem::RegexpMatchExpr {
                node: e.loc,
                pattern: format!("(?s){pattern}"),
                expr: Box::new(lhs),
            });
            if op == "not like" {
                return (
                    sem::Expr::Unary(sem::UnaryExpr {
                        node: e.loc,
                        op: "!".into(),
                        operand: Box::new(expr),
                    }),
                    Type::BOOL,
                );
            }
            return (expr, Type::BOOL);
        }
        if (op == "in" || op == "not in")
            && let sem::Expr::Subquery(q) = &mut rhs
        {
            q.array = true;
        }
        match op.as_str() {
            "=" => op = "==".into(),
            "<>" => op = "!=".into(),
            "||" => {
                self.stringy(e.lhs.loc(), &lhs_type);
                self.stringy(e.rhs.loc(), &rhs_type);
                return (
                    sem::Expr::Call(sem::CallExpr {
                        node: e.loc,
                        tag: "concat".into(),
                        args: vec![lhs, rhs],
                    }),
                    Type::STRING,
                );
            }
            "not in" => {
                self.ck_binary(&op, e.loc, e.lhs.loc(), e.rhs.loc(), &lhs_type, &rhs_type);
                return (
                    sem::new_unary(e.loc, "!", sem::new_binary(e.loc, "in", lhs, rhs)),
                    Type::BOOL,
                );
            }
            "::" => {
                let typ = self.ck_cast_type(&lhs_type, &rhs);
                return (
                    sem::Expr::Call(sem::CallExpr {
                        node: e.loc,
                        tag: "cast".into(),
                        args: vec![lhs, rhs],
                    }),
                    typ,
                );
            }
            _ => {}
        }
        let typ = self.ck_binary(&op, e.loc, e.lhs.loc(), e.rhs.loc(), &lhs_type, &rhs_type);
        (
            sem::Expr::Binary(sem::BinaryExpr {
                node: e.loc,
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            }),
            typ,
        )
    }

    fn stringy(&mut self, loc: Loc, typ: &Type) {
        if !has_string(typ) {
            self.error(loc, "expected type string");
        }
    }

    fn is_index_of_this(&mut self, lhs: &sem::Expr, rhs: &sem::Expr) -> Option<sem::ThisExpr> {
        if let sem::Expr::This(this) = lhs
            && let Some(s) = self.maybe_eval_string(rhs)
        {
            let mut this = this.clone();
            sem::chain_append(&mut this.chain, &s, false);
            return Some(this);
        }
        None
    }

    pub fn expr_nullable(
        &mut self,
        e: Option<&ast::Expr>,
        in_type: &Type,
    ) -> (Option<sem::Expr>, Type) {
        match e {
            None => (None, Type::NULL),
            Some(e) => {
                let (x, t) = self.expr(e, in_type);
                (Some(x), t)
            }
        }
    }

    fn sem_case_expr(&mut self, c: &ast::CaseExpr, in_type: &Type) -> (sem::Expr, Type) {
        let (e, expr_type) = self.expr_nullable(c.expr.as_ref(), in_type);
        let mut out;
        let else_type;
        if let Some(x) = &c.else_ {
            let (o, t) = self.expr(x, in_type);
            out = o;
            else_type = t;
        } else if self.sql_scope().is_some() {
            out = sem::Expr::Primitive(sem::PrimitiveExpr {
                node: c.loc,
                value: "null".into(),
            });
            else_type = Type::NULL;
        } else if let Some(e) = &e {
            out = sem::new_structured_error(
                c.loc,
                "case: no clause matched and no else provided",
                e.clone(),
            );
            else_type = self.unknown();
        } else {
            out = sem::new_string_error(c.loc, "case: no clause matched and no else provided");
            else_type = self.unknown();
        }
        let mut types = vec![else_type];
        let mut then_errs = Vec::new();
        for when in c.whens.iter().rev() {
            let (mut cond, cond_type) = self.expr(&when.cond, in_type);
            if let Some(e) = &e {
                cond = sem::new_binary(c.loc, "==", e.clone(), cond);
                self.ck_comparison("==", when.cond.loc(), &expr_type, &cond_type);
            } else {
                self.ck_boolean(when.cond.loc(), &cond_type);
            }
            self.push_errs();
            // The then expression is evaluated only when cond is true.
            let narrowed = self.ck_narrow(in_type, &cond);
            let (then, then_type) = self.expr(&when.then, &narrowed);
            out = sem::Expr::Cond(sem::CondExpr {
                node: c.loc,
                cond: Box::new(cond),
                then: Box::new(then),
                else_: Some(Box::new(out)),
            });
            let errs = self.pop_errs();
            if !errs.is_empty() {
                then_errs.push(errs);
            }
            types.push(then_type);
        }
        if then_errs.len() == c.whens.len() {
            // All the paths have errors so report them.
            for errs in then_errs {
                self.keep_errs(errs);
            }
        }
        let typ = self.ck_fuse(&types);
        (out, typ)
    }

    /// Go's `semGet`: translates get(table, key), which looks up the row
    /// of table whose primary key (the table's primary sort key) is key,
    /// or none if there's no such row, into get(<table ID>, <ref>,
    /// <commit ID>, key).  table is a table argument (see [`Self::table_arg`])
    /// and is resolved at compile time to the commit it reads: the head of
    /// its branch or the commit it names.
    fn sem_get(&mut self, call: &ast::CallExpr, in_type: &Type) -> (sem::Expr, Type) {
        if let Err(err) = functions::check_arg_count(call.args.len(), 2, 2) {
            self.error(call.loc, err);
            return (sem::Expr::bad(), self.unknown());
        }
        let Some(tbl) = self.table_arg("get", call) else {
            return (sem::Expr::bad(), self.unknown());
        };
        let (key, key_type) = self.expr(&call.args[1], in_type);
        self.ck_not_missing(key.node(), &key_type);
        let mut args = self.table_ref_args(call.args[0].loc(), &tbl);
        args.push(key);
        let mut typ = self.table_type(call.loc, tbl.id, tbl.commit);
        if !super::is_unknown(&typ) {
            typ = self.ck_or_none(&typ);
        }
        (sem::new_call(call.loc, "get", args), typ)
    }

    /// Go's `semPut`: translates put(table, row), which puts row into
    /// table if the table has no row with row's primary key and evaluates
    /// to row's primary key, into put(<table ID>, <branch>, <commit ID>,
    /// row), where commit is the head of the branch at compile time.
    /// table is a table argument (see [`Self::table_arg`]) that must name
    /// a branch.
    fn sem_put(&mut self, call: &ast::CallExpr, in_type: &Type) -> (sem::Expr, Type) {
        if let Err(err) = functions::check_arg_count(call.args.len(), 2, 2) {
            self.error(call.loc, err);
            return (sem::Expr::bad(), self.unknown());
        }
        let Some(tbl) = self.table_arg("put", call) else {
            return (sem::Expr::bad(), self.unknown());
        };
        if tbl.is_commit {
            self.error(
                call.args[0].loc(),
                format!(
                    "put: cannot write to commit {} (name a branch)",
                    tbl.reference
                ),
            );
            return (sem::Expr::bad(), self.unknown());
        }
        let (row, row_type) = self.expr(&call.args[1], in_type);
        self.ck_not_missing(row.node(), &row_type);
        let mut args = self.table_ref_args(call.args[0].loc(), &tbl);
        args.push(row);
        let mut typ = self.unknown();
        if let Some(key_path) = self.env.table_key(tbl.id)
            && let Some(key_type) = key_type_of(&row_type, &key_path)
        {
            typ = self.sctx.lookup_type_ref(&tbl.id.0, &key_type);
        }
        (sem::new_call(call.loc, "put", args), typ)
    }

    /// Go's `tableRef.args`: the arguments of a call of get or put that
    /// identify `r`.
    fn table_ref_args(&self, n: Node, r: &TableRef) -> Vec<sem::Expr> {
        vec![
            self.literal_string(n, &r.id.to_string()),
            self.literal_string(n, &r.reference),
            self.literal_string(n, &r.commit.to_string()),
        ]
    }

    /// Go's `tableArg`: resolves the first argument of call, a call of the
    /// function fname, which names a table and optionally a branch or
    /// commit of it.  The argument is a table name (an identifier or a
    /// string), a table ID (a uuid literal or a string), or a string of the
    /// form "table@branch" or "table@commit", where table is a name or ID
    /// and commit is a commit ID.  The branch is main if it isn't given.
    fn table_arg(&mut self, fname: &str, call: &ast::CallExpr) -> Option<TableRef> {
        let mut name = String::new();
        let mut quoted = false;
        match &call.args[0] {
            ast::Expr::IDExpr(arg) => name = arg.id.name.clone(),
            ast::Expr::DoubleQuoteExpr(arg) => {
                name = arg.text.clone();
                quoted = true;
            }
            ast::Expr::Primitive(arg) => {
                if arg.typ == "uuid" {
                    name = arg.text.clone();
                } else if arg.typ == "string" {
                    name = arg.text.clone();
                    quoted = true;
                }
            }
            _ => {}
        }
        if name.is_empty() {
            self.error(
                call.args[0].loc(),
                format!("{fname}: first argument must name a table"),
            );
            return None;
        }
        let mut reference = "main".to_string();
        if quoted {
            if let Err(err) = functions::parse_committish(&name) {
                self.error(call.args[0].loc(), format!("{fname}: {err}"));
                return None;
            }
            // Go's ParseCommittish splits at the last '@'.
            if let Some(i) = name.rfind('@') {
                let branch = name[i + 1..].to_string();
                name.truncate(i);
                if !branch.is_empty() {
                    reference = branch;
                }
            }
        }
        if !self.env.is_attached() {
            self.error(call.loc, format!("{fname}: no database attached"));
            return None;
        }
        let id = match self.env.table_id(&name) {
            Ok(id) => id,
            Err(err) => {
                self.error(call.args[0].loc(), err);
                return None;
            }
        };
        if let Some(commit) = Uuid::parse_id(&reference) {
            return Some(TableRef {
                id,
                reference,
                is_commit: true,
                commit,
            });
        }
        match self.env.commit_object(id, &reference) {
            Ok(commit) => Some(TableRef {
                id,
                reference,
                is_commit: false,
                commit,
            }),
            Err(err) => {
                self.error(call.args[0].loc(), err);
                None
            }
        }
    }

    /// Go's `semDeref`: translates deref(ref), which evaluates to the row
    /// of a table that ref refers to.  If the type of ref is a ref type (or
    /// a union of them), the type of deref is that of the rows of the
    /// tables' main branches or none.
    fn sem_deref(&mut self, call: &ast::CallExpr, in_type: &Type) -> (sem::Expr, Type) {
        if let Err(err) = functions::check_arg_count(call.args.len(), 1, 1) {
            self.error(call.loc, err);
            return (sem::Expr::bad(), self.unknown());
        }
        let (r, ref_type) = self.expr(&call.args[0], in_type);
        self.ck_not_missing(r.node(), &ref_type);
        let e = sem::new_call(call.loc, "deref", vec![r]);
        if has_unknown(&ref_type) {
            return (e, self.unknown());
        }
        let mut refs = Vec::new();
        let mut passed = Vec::new();
        collect_refs(&ref_type, &mut refs, &mut passed);
        if refs.is_empty() {
            let ts = self.ck_format_type(&ref_type);
            self.error(
                call.args[0].loc(),
                format!("deref: argument of type {ts} is not a ref"),
            );
            return (sem::Expr::bad(), self.unknown());
        }
        let mut types = passed;
        for table in refs {
            let table = Uuid(table);
            let Ok(commit) = self.env.commit_object(table, "main") else {
                // The table may have been removed since the refs were
                // created, so deref reports an error for each of its refs
                // when the query runs instead of failing the query.
                return (e, self.unknown());
            };
            let table_type = self.table_type(call.loc, table, commit);
            if super::is_unknown(&table_type) {
                return (e, self.unknown());
            }
            types.push(table_type);
        }
        let fused = self.ck_fuse(&types);
        (e, self.ck_or_none(&fused))
    }

    /// Go's `semResolve`: translates resolve(val), which evaluates to val
    /// with each ref in it replaced by its row.  Its type is val's type
    /// with each ref type replaced by the type of the rows of its table's
    /// main branch.
    fn sem_resolve(&mut self, call: &ast::CallExpr, in_type: &Type) -> (sem::Expr, Type) {
        if let Err(err) = functions::check_arg_count(call.args.len(), 1, 1) {
            self.error(call.loc, err);
            return (sem::Expr::bad(), self.unknown());
        }
        let (val, val_type) = self.expr(&call.args[0], in_type);
        self.ck_not_missing(val.node(), &val_type);
        let e = sem::new_call(call.loc, "resolve", vec![val]);
        if has_unknown(&val_type) {
            return (e, self.unknown());
        }
        match self.resolve_type(call, &val_type) {
            Some(typ) => (e, typ),
            None => (e, self.unknown()),
        }
    }

    /// Go's `resolveType`: `typ` with each ref type replaced by the type of
    /// the rows of its table's main branch (and a named type with refs by
    /// its underlying type, as resolve does), or `None` if a table's type
    /// is unknown.
    fn resolve_type(&mut self, call: &ast::CallExpr, typ: &Type) -> Option<Type> {
        Some(match typ {
            Type::Ref(r) => {
                let table = Uuid(r.0);
                let commit = self.env.commit_object(table, "main").ok()?;
                let table_type = self.table_type(call.loc, table, commit);
                if super::is_unknown(&table_type) {
                    return None;
                }
                table_type
            }
            Type::Named(n) => {
                let inner = self.resolve_type(call, n.inner())?;
                if inner == *n.inner() {
                    return Some(typ.clone());
                }
                inner
            }
            Type::Record(r) => {
                let mut fields = Vec::with_capacity(r.len());
                for f in r.iter() {
                    fields.push(Field::new(f.name.clone(), self.resolve_type(call, &f.ty)?));
                }
                self.sctx.must_lookup_type_record(fields)
            }
            Type::Array(a) => {
                let inner = self.resolve_type(call, a.wrapped())?;
                self.sctx.lookup_type_array(&inner)
            }
            Type::Set(s) => {
                let inner = self.resolve_type(call, s.wrapped())?;
                self.sctx.lookup_type_set(&inner)
            }
            Type::Map(m) => {
                let key = self.resolve_type(call, &m.0)?;
                let val = self.resolve_type(call, &m.1)?;
                self.sctx.lookup_type_map(&key, &val)
            }
            Type::Option(o) => {
                let inner = self.resolve_type(call, o.wrapped())?;
                self.sctx.lookup_type_option(&inner)
            }
            Type::Union(u) => {
                let mut types = Vec::with_capacity(u.len());
                for m in u.iter() {
                    types.push(self.resolve_type(call, m)?);
                }
                self.ck_fuse(&types)
            }
            Type::Super(s) => {
                // E.g., the fused type of a table field that has refs in
                // some rows and is missing in others.
                let inner = self.resolve_type(call, s.wrapped())?;
                self.sctx.lookup_type_super(&inner).ok()?
            }
            _ => typ.clone(),
        })
    }

    pub fn sem_call(&mut self, call: &ast::CallExpr, in_type: &Type) -> (sem::Expr, Type) {
        if let Some(out) = self.maybe_convert_agg(call, in_type) {
            return out;
        }
        match &call.func {
            ast::Expr::FuncNameExpr(f) => {
                if f.name == "ok" {
                    if let Err(err) = functions::check_arg_count(call.args.len(), 1, 1) {
                        self.error(call.loc, err);
                        return (sem::Expr::bad(), self.unknown());
                    }
                    self.push_errs();
                    let (e, typ) = self.expr(&call.args[0], in_type);
                    let c = sem::new_call(call.loc, "ok", vec![e]);
                    let errs = self.pop_errs();
                    let t = self.ck_check_ok(&typ, errs);
                    return (c, t);
                }
                let lower = f.name.to_lowercase();
                if lower == "get" && self.lookup_entry(&f.name).is_none() {
                    return self.sem_get(call, in_type);
                }
                if lower == "put" && self.lookup_entry(&f.name).is_none() {
                    return self.sem_put(call, in_type);
                }
                if lower == "deref" && self.lookup_entry(&f.name).is_none() {
                    return self.sem_deref(call, in_type);
                }
                if lower == "resolve" && self.lookup_entry(&f.name).is_none() {
                    return self.sem_resolve(call, in_type);
                }
                if lower == "is_ok" {
                    // is_ok(e) is ok(e) != none so the type errors in e are
                    // handled as for ok().
                    if let Err(err) = functions::check_arg_count(call.args.len(), 1, 1) {
                        self.error(call.loc, err);
                        return (sem::Expr::bad(), self.unknown());
                    }
                    self.push_errs();
                    let (e, typ) = self.expr(&call.args[0], in_type);
                    let ok_call = sem::new_call(call.loc, "ok", vec![e]);
                    let errs = self.pop_errs();
                    self.ck_check_ok(&typ, errs);
                    return (is_ok(call.loc, ok_call, &self.defs), Type::BOOL);
                }
                if lower == "position" && call.args.len() == 1 {
                    // The in of SQL's position(sub IN s) is syntax rather than
                    // the in operator so it isn't checked as one.
                    if let ast::Expr::BinaryExpr(b) = &call.args[0]
                        && b.op.eq_ignore_ascii_case("in")
                    {
                        let (lhs, _) = self.expr(&b.lhs, in_type);
                        let (rhs, _) = self.expr(&b.rhs, in_type);
                        let args = vec![sem::new_binary(b.loc, "in", lhs, rhs)];
                        return self.sem_call_by_name(
                            call,
                            &f.name,
                            args,
                            vec![Type::BOOL],
                            in_type,
                        );
                    }
                }
                let (args, arg_types) = match self.lookup_entry(&f.name) {
                    // An operator's arguments aren't evaluated on the rows of the
                    // SQL scope (see resolve_thunk).
                    Some(Entry::OpDecl(_)) => self.off_sql_rows(|t| t.exprs(&call.args, in_type)),
                    _ => self.exprs(&call.args, in_type),
                };
                self.sem_call_by_name(call, &f.name, args, arg_types, in_type)
            }
            ast::Expr::LambdaExpr(f) => {
                self.check_lambda_params(f);
                let (args, arg_types) = self.exprs(&call.args, in_type);
                let id = self
                    .resolver
                    .new_func_decl("lambda", f.clone(), self.scope.clone());
                self.must_resolve_call(f.loc, &id, args, &arg_types)
            }
            _ => panic!("unexpected call function"),
        }
    }

    fn maybe_subquery(
        &mut self,
        n: Node,
        name: &str,
        _in_type: &Type,
    ) -> Option<(sem::SubqueryExpr, Type)> {
        let (seq, typ) = self.lookup_query(name)?;
        Some(self.new_subquery_expr(n, false, false, seq, &typ))
    }

    fn sem_call_by_name(
        &mut self,
        call: &ast::CallExpr,
        name: &str,
        args: Vec<sem::Expr>,
        arg_types: Vec<Type>,
        in_type: &Type,
    ) -> (sem::Expr, Type) {
        if let Some((subquery, typ)) = self.maybe_subquery_call(call, name, in_type) {
            return (sem::Expr::Subquery(subquery), typ);
        }
        // Check if the name resolves to a symbol in scope.
        if let Some(entry) = self.lookup_entry(name) {
            match entry {
                Entry::FuncParamValue => {
                    self.error(
                        call.loc,
                        format!(
                            "function called via parameter {} is bound to a non-function",
                            quote(name)
                        ),
                    );
                    return (sem::Expr::bad(), self.unknown());
                }
                Entry::FuncParamLambda { param, id } => {
                    if is_builtin(&id) {
                        // Check argument count here for builtin functions.
                        if let Err(err) = functions::check_new(&id, args.len()) {
                            self.error(
                                call.loc,
                                format!(
                                    "function {} called via parameter {}: {err}",
                                    quote(&id),
                                    quote(&param)
                                ),
                            );
                            return (sem::Expr::bad(), self.unknown());
                        }
                        self.ck_func_args(&id, &args, &arg_types);
                        return (sem::new_call(call.loc, &id, args), self.unknown()); //XXX type check call
                    }
                    return self.must_resolve_call(call.loc, &id, args, &arg_types);
                }
                Entry::OpDecl(_) => {
                    self.error(
                        call.loc,
                        format!(
                            "cannot call user operator {} in an expression (consider subquery syntax)",
                            quote(name)
                        ),
                    );
                    return (sem::Expr::bad(), self.unknown());
                }
                Entry::FuncDecl(id) => {
                    return self.must_resolve_call(call.loc, &id, args, &arg_types);
                }
                Entry::ConstDecl(_) | Entry::QueryDecl(_) | Entry::Expr(_) => {
                    self.error(call.loc, format!("{} is not a function", quote(name)));
                    return (sem::Expr::bad(), self.unknown());
                }
                Entry::Thunk(th) => {
                    // We're calling a function that is a user-operator parameter.
                    // It must be bound to a function.
                    let (f, _) = self.resolve_thunk(&th, in_type);
                    let sem::Expr::FuncRef(func_ref) = &f else {
                        self.error(
                            call.loc,
                            format!(
                                "function called via parameter {} is not a function",
                                quote(name)
                            ),
                        );
                        return (sem::Expr::bad(), self.unknown());
                    };
                    return self.must_resolve_call(call.loc, &func_ref.id, args, &arg_types);
                }
            }
        }
        let mut args = args;
        let mut nargs = args.len();
        let name_lower = name.to_lowercase();
        match name_lower.as_str() {
            "is_ok" => {
                if let Err(err) = functions::check_arg_count(nargs, 1, 1) {
                    self.error(call.loc, err);
                    return (sem::Expr::bad(), self.unknown());
                }
                return (
                    is_ok(call.loc, sem::new_call(call.loc, "ok", args), &self.defs),
                    Type::BOOL,
                );
            }
            "map" => return self.sem_map_call(call, args, arg_types),
            "iterate" => return self.sem_iterate_call(call, args, arg_types),
            "grep" => {
                if let Err(err) = functions::check_arg_count(nargs, 2, 2) {
                    self.error(call.loc, err);
                    return (sem::Expr::bad(), self.unknown());
                }
                let Some(pattern) = self.maybe_eval_string(&args[0]) else {
                    return (sem::new_call(call.loc, "grep", args), Type::BOOL);
                };
                if let Err(err) = functions::compile_regexp(&pattern) {
                    self.error(call.args[0].loc(), err);
                    return (sem::Expr::bad(), self.unknown());
                }
                let e = args.swap_remove(1);
                return (
                    sem::Expr::RegexpSearch(sem::RegexpSearchExpr {
                        node: call.loc,
                        pattern,
                        expr: Box::new(e),
                    }),
                    Type::BOOL,
                );
            }
            _ => {
                if name_lower == "position"
                    && nargs == 1
                    && let sem::Expr::Binary(b) = &args[0]
                    && b.op.to_lowercase() == "in"
                {
                    // Support for SQL style position function call.
                    args = vec![(*b.rhs).clone(), (*b.lhs).clone()];
                    nargs = 2;
                }
                if let Err(err) = functions::check_new(&name_lower, nargs) {
                    self.error(call.loc, err);
                    return (sem::Expr::bad(), self.unknown());
                }
            }
        }
        let e = sem::CallExpr {
            node: call.loc,
            tag: name_lower,
            args,
        };
        let typ = self.ck_call_builtin(&e, &arg_types);
        (sem::Expr::Call(e), typ)
    }

    fn maybe_subquery_call(
        &mut self,
        call: &ast::CallExpr,
        name: &str,
        in_type: &Type,
    ) -> Option<(sem::SubqueryExpr, Type)> {
        let decl = self.lookup_op(name).ok().flatten()?;
        if decl.borrow().bad {
            return None;
        }
        let (user_op, typ) =
            self.with_in_body(false, |t| t.user_op(call.loc, &decl, &call.args, in_type));
        Some(self.new_subquery_expr(call.loc, false, false, user_op, &typ))
    }

    fn sem_map_call(
        &mut self,
        call: &ast::CallExpr,
        args: Vec<sem::Expr>,
        arg_types: Vec<Type>,
    ) -> (sem::Expr, Type) {
        if args.len() != 2 {
            self.error(call.loc, "map requires two arguments");
            return (sem::Expr::bad(), self.unknown());
        }
        let sem::Expr::FuncRef(r) = &args[1] else {
            self.error(call.loc, "second argument to map must be a function");
            return (sem::Expr::bad(), self.unknown());
        };
        let Some(elem_type) = self.ck_map_elem_type(&arg_types[0]) else {
            self.error(call.loc, "map expression must be an array or set");
            return (sem::Expr::bad(), self.unknown());
        };
        let map_args = vec![sem::new_this(call.args[1].loc(), Vec::new())];
        let map_types = vec![elem_type];
        self.push_errs();
        let (e, typ) = self.resolve_call(call.args[1].loc(), &r.id.clone(), map_args, &map_types);
        let errs = self.pop_errs();
        for err in errs {
            self.error(err.loc, format!("in function called from map: {}", err.err));
        }
        let rt = self.ck_map_result_type(&arg_types[0], &typ);
        let mut args = args;
        if let sem::Expr::Call(call_expr) = &e {
            let call_expr = call_expr.clone();
            let expr = args.swap_remove(0);
            return (
                sem::Expr::MapCall(sem::MapCallExpr {
                    node: call.loc,
                    expr: Box::new(expr),
                    lambda: call_expr,
                }),
                rt,
            );
        }
        (e, rt)
    }

    /// `iterate(x, &f, max)` and `iterate(x, &f, max, &done)` (see
    /// [`sem::IterateCallExpr`]).  `f` and `done` are called on `this`,
    /// the current value, as `map` calls its function on each element.
    /// `max` must be a constant integer from 1 to [`ITERATE_MAX_ROUNDS`],
    /// and `f` must return the type of its argument.
    fn sem_iterate_call(
        &mut self,
        call: &ast::CallExpr,
        args: Vec<sem::Expr>,
        arg_types: Vec<Type>,
    ) -> (sem::Expr, Type) {
        if args.len() != 3 && args.len() != 4 {
            self.error(call.loc, "iterate requires three or four arguments");
            return (sem::Expr::bad(), self.unknown());
        }
        let sem::Expr::FuncRef(r) = &args[1] else {
            self.error(
                call.args[1].loc(),
                "second argument to iterate must be a function",
            );
            return (sem::Expr::bad(), self.unknown());
        };
        let f_id = r.id.clone();
        let done_id = match args.get(3) {
            None => None,
            Some(sem::Expr::FuncRef(r)) => Some(r.id.clone()),
            Some(_) => {
                self.error(
                    call.args[3].loc(),
                    "fourth argument to iterate must be a function",
                );
                return (sem::Expr::bad(), self.unknown());
            }
        };
        let max = match self.maybe_eval(&args[2], true) {
            Some(v) if is_integer_type(&v.typ) && !v.is_null() => {
                let n = v.as_int();
                // An unsigned value too big for an int64 is negative here.
                if (1..=ITERATE_MAX_ROUNDS).contains(&n) {
                    n
                } else {
                    self.error(
                        call.args[2].loc(),
                        format!("iterate: max rounds must be from 1 to {ITERATE_MAX_ROUNDS}"),
                    );
                    return (sem::Expr::bad(), self.unknown());
                }
            }
            _ => {
                self.error(
                    call.args[2].loc(),
                    "iterate: max rounds must be a constant integer",
                );
                return (sem::Expr::bad(), self.unknown());
            }
        };
        let in_type = arg_types[0].clone();
        let this = || sem::new_this(call.args[1].loc(), Vec::new());
        self.push_errs();
        let (f, f_type) = self.resolve_call(
            call.args[1].loc(),
            &f_id,
            vec![this()],
            std::slice::from_ref(&in_type),
        );
        let errs = self.pop_errs();
        for err in errs {
            self.error(
                err.loc,
                format!("in function called from iterate: {}", err.err),
            );
        }
        let typ = match self.ck_iterate_type(&in_type, &f_type) {
            Ok(t) => t,
            Err(err) => {
                self.error(call.args[1].loc(), err);
                return (sem::Expr::bad(), self.unknown());
            }
        };
        let sem::Expr::Call(lambda) = &f else {
            if !matches!(f, sem::Expr::Bad(_)) {
                self.error(
                    call.args[1].loc(),
                    "second argument to iterate must be a function",
                );
            }
            return (sem::Expr::bad(), self.unknown());
        };
        let done = match done_id {
            None => None,
            Some(id) => {
                self.push_errs();
                let (d, d_type) = self.resolve_call(
                    call.args[3].loc(),
                    &id,
                    vec![this()],
                    std::slice::from_ref(&in_type),
                );
                let errs = self.pop_errs();
                for err in errs {
                    self.error(
                        err.loc,
                        format!("in function called from iterate: {}", err.err),
                    );
                }
                if let Err(err) = self.ck_iterate_done_type(&d_type) {
                    self.error(call.args[3].loc(), err);
                    return (sem::Expr::bad(), self.unknown());
                }
                let sem::Expr::Call(d) = &d else {
                    if !matches!(d, sem::Expr::Bad(_)) {
                        self.error(
                            call.args[3].loc(),
                            "fourth argument to iterate must be a function",
                        );
                    }
                    return (sem::Expr::bad(), self.unknown());
                };
                Some(d.clone())
            }
        };
        let mut args = args;
        let expr = args.swap_remove(0);
        (
            sem::Expr::IterateCall(sem::IterateCallExpr {
                node: call.loc,
                expr: Box::new(expr),
                lambda: lambda.clone(),
                max,
                done,
            }),
            typ,
        )
    }

    fn sem_extract_expr(
        &mut self,
        e: Loc,
        part_expr: &ast::Expr,
        arg_expr: &ast::Expr,
        in_type: &Type,
    ) -> (sem::Expr, Type) {
        let partstr = match part_expr {
            ast::Expr::IDExpr(p) => p.id.name.clone(),
            ast::Expr::DoubleQuoteExpr(p) => match quote_string(p) {
                Some(s) => s,
                None => {
                    self.error(part_expr.loc(), "part must be an identifier or string");
                    return (sem::Expr::bad(), self.unknown());
                }
            },
            ast::Expr::Primitive(p) if p.typ == "string" => p.text.clone(),
            _ => {
                self.error(part_expr.loc(), "part must be an identifier or string");
                return (sem::Expr::bad(), self.unknown());
            }
        };
        let (arg, _) = self.expr(arg_expr, in_type);
        (
            sem::new_call(
                e,
                "date_part",
                vec![
                    self.literal_string(part_expr.loc(), &partstr.to_lowercase()),
                    arg,
                ],
            ),
            Type::INT64,
        )
    }

    pub fn exprs(&mut self, input: &[ast::Expr], in_type: &Type) -> (Vec<sem::Expr>, Vec<Type>) {
        let mut exprs = Vec::with_capacity(input.len());
        let mut types = Vec::with_capacity(input.len());
        for e in input {
            let (x, t) = self.expr(e, in_type);
            exprs.push(x);
            types.push(t);
        }
        (exprs, types)
    }

    pub fn assignments(
        &mut self,
        assignments: &[ast::Assignment],
        in_type: &Type,
    ) -> (Vec<sem::Assignment>, Vec<PathType>) {
        let mut exprs = Vec::new();
        let mut paths = Vec::new();
        for a in assignments {
            let (e, p) = self.assignment(a, in_type);
            exprs.push(e);
            paths.push(p);
        }
        (exprs, paths)
    }

    pub fn assignment(
        &mut self,
        assign: &ast::Assignment,
        in_type: &Type,
    ) -> (sem::Assignment, PathType) {
        let (rhs, typ) = self.expr(&assign.rhs, in_type);
        let mut lhs = match &assign.lhs {
            None => sem::new_this(
                assign.rhs.loc(),
                sem::new_chain(&[derive_name_from_expr(&assign.rhs)]),
            ),
            Some(l) => self.lval(l),
        };
        let path = is_lval(&lhs);
        // In SQL scope, lval has reported the assignment already.
        if path.is_none() && self.sql_scope().is_none() {
            self.error(assign.loc, "illegal left-hand side of assignment");
            lhs = sem::Expr::bad();
        }
        if let sem::Expr::This(this) = &lhs
            && this.chain.is_empty()
        {
            self.error(assign.loc, "cannot assign to 'this'");
            lhs = sem::Expr::bad();
        }
        (
            sem::Assignment {
                node: assign.loc,
                lhs,
                rhs,
            },
            PathType {
                path: path.unwrap_or_default(),
                typ,
            },
        )
    }

    fn lval(&mut self, e: &ast::Expr) -> sem::Expr {
        if self.sql_scope().is_some() {
            // Go panics here (see port/DIVERGENCES.md).
            self.error(
                e.loc(),
                "assignments in a pipe subquery of a SQL expression are not supported",
            );
            return sem::Expr::bad();
        }
        let unknown = self.unknown();
        if let ast::Expr::IDExpr(id) = e {
            return self.id_expr(id, true, &unknown).0;
        }
        self.expr(e, &unknown).0
    }

    pub fn fields(&mut self, exprs: &[ast::Expr], in_type: &Type) -> (Vec<sem::Expr>, Vec<Type>) {
        let mut fields = Vec::new();
        let mut types = Vec::new();
        for e in exprs {
            let (f, t) = self.field(e, in_type);
            fields.push(f);
            types.push(t);
        }
        (fields, types)
    }

    /// semField analyzes the expression f and makes sure that it's
    /// a field reference returning an error if not.
    fn field(&mut self, f: &ast::Expr, in_type: &Type) -> (sem::Expr, Type) {
        let (e, typ) = self.expr(f, in_type);
        match &e {
            sem::Expr::This(this) => {
                if this.chain.is_empty() {
                    self.error(f.loc(), "cannot use 'this' as a field reference");
                    return (sem::Expr::bad(), self.unknown());
                }
                (e, typ)
            }
            sem::Expr::Bad(_) => (e, self.unknown()),
            _ => {
                self.error(f.loc(), "invalid expression used as a field");
                (sem::Expr::bad(), self.unknown())
            }
        }
    }

    pub fn maybe_convert_agg(
        &mut self,
        call: &ast::CallExpr,
        in_type: &Type,
    ) -> Option<(sem::Expr, Type)> {
        let ast::Expr::FuncNameExpr(name) = &call.func else {
            return None;
        };
        let name_lower = name.name.to_lowercase();
        if !functions::is_agg_func(&name_lower) {
            return None;
        }
        let nparams = functions::agg_num_params(&name_lower);
        if let Err(err) = functions::check_arg_count(call.args.len(), 0, 1 + nparams) {
            if name_lower == "min" || name_lower == "max" {
                // min and max are special cases as they are also functions.
                return None;
            }
            self.error(call.loc, err);
            return Some((sem::Expr::bad(), self.unknown()));
        }
        let e = call.args.first();
        let params = if call.args.len() > 1 {
            &call.args[1..]
        } else {
            &[][..]
        };
        Some(self.agg_func(call.loc, &name_lower, e, params, None, false, in_type))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn agg_func(
        &mut self,
        n: Node,
        name: &str,
        arg: Option<&ast::Expr>,
        params: &[ast::Expr],
        filter: Option<&ast::Expr>,
        distinct: bool,
        in_type: &Type,
    ) -> (sem::Expr, Type) {
        let mut in_type = in_type.clone();
        let saved_arg_type = self.agg_arg_type.take();
        if let Some(t) = &saved_arg_type {
            in_type = t.clone();
        }
        let out = self.agg_func_inner(n, name, arg, params, filter, distinct, &in_type);
        self.agg_arg_type = saved_arg_type;
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn agg_func_inner(
        &mut self,
        n: Node,
        name: &str,
        arg: Option<&ast::Expr>,
        params: &[ast::Expr],
        filter: Option<&ast::Expr>,
        distinct: bool,
        in_type: &Type,
    ) -> (sem::Expr, Type) {
        // If we are in the context of a having clause, re-expose the select schema
        // since the agg func's arguments and where clause operate on the input relation
        // not the output.
        let scope = match self.sql_scope().as_ref() {
            Some(RelScope::Select(s)) => Some(s.clone()),
            _ => None,
        };
        let mut saved_out = None;
        if let Some(scope) = &scope {
            let mut s = scope.borrow_mut();
            if !s.agg_ok {
                let gbl = s.group_by_loc;
                drop(s);
                if let Some(gbl) = gbl {
                    self.error(
                        gbl,
                        format!(
                            "aggregate function {} cannot appear in GROUP BY via positional reference",
                            quote(name)
                        ),
                    );
                } else {
                    self.error(
                        n,
                        format!(
                            "aggregate function {} called in non-aggregate context",
                            quote(name)
                        ),
                    );
                }
                return (sem::Expr::bad(), self.unknown());
            }
            s.agg_ok = false;
            saved_out = Some(s.out.take());
        }
        let (filter_expr, filter_type) = self.expr_nullable(filter, in_type);
        let mut arg_in_type = in_type.clone();
        if let Some(fe) = &filter_expr {
            // The argument is evaluated only for the values where the
            // filter is true.
            arg_in_type = self.ck_narrow(in_type, fe);
        }
        let (arg_expr, arg_type) = self.expr_nullable(arg, &arg_in_type);
        let agg_params = self.agg_params(n, name, params);
        let f = sem::AggFunc {
            node: n,
            name: name.to_string(),
            distinct,
            expr: arg_expr.map(Box::new),
            params: agg_params,
            filter: filter_expr.map(Box::new),
        };
        let restore =
            |scope: &Option<std::rc::Rc<std::cell::RefCell<super::schema::SelectScope>>>,
             saved_out: Option<Option<std::rc::Rc<super::schema::StaticTable>>>| {
                if let (Some(scope), Some(out)) = (scope, saved_out) {
                    let mut s = scope.borrow_mut();
                    s.agg_ok = true;
                    s.out = out;
                }
            };
        let Some(sscope) = &scope else {
            let typ = self.ck_agg_func(
                name,
                arg.map(|a| a.loc()),
                &arg_type,
                filter.map(|f| f.loc()),
                &filter_type,
            );
            return (sem::Expr::AggFunc(f), typ);
        };
        let found = {
            let s = sscope.borrow();
            s.aggs.iter().enumerate().find_map(|(k, previous)| {
                let same = f.name == previous.name
                    && f.distinct == previous.distinct
                    && super::compare::eq_opt_expr(f.expr.as_deref(), previous.expr.as_deref())
                    && super::compare::eq_exprs(&f.params, &previous.params)
                    && super::compare::eq_opt_expr(f.filter.as_deref(), previous.filter.as_deref());
                if same {
                    Some((k, s.agg_types[k].clone()))
                } else {
                    None
                }
            })
        };
        if let Some((k, typ)) = found {
            restore(&scope, saved_out);
            return (sem::Expr::AggRef(sem::AggRef { node: n, index: k }), typ);
        }
        let typ = self.ck_agg_func(
            name,
            arg.map(|a| a.loc()),
            &arg_type,
            filter.map(|f| f.loc()),
            &filter_type,
        );
        let index = {
            let mut s = sscope.borrow_mut();
            s.aggs.push(f);
            s.agg_types.push(typ.clone());
            s.aggs.len() - 1
        };
        restore(&scope, saved_out);
        (sem::Expr::AggRef(sem::AggRef { node: n, index }), typ)
    }

    /// aggParams evaluates the constant parameters of aggregate function name,
    /// e.g., q in quantile(x, q), and checks them.
    fn agg_params(&mut self, n: Node, name: &str, params: &[ast::Expr]) -> Vec<sem::Expr> {
        let mut exprs = Vec::new();
        let mut vals = Vec::new();
        for p in params {
            let (e, _) = self.expr(p, &Type::NULL);
            let Some(val) = self.must_eval(&e) else {
                return vec![sem::Expr::bad()];
            };
            exprs.push(sem::new_literal(
                p.loc(),
                &val.val,
                &val.typ,
                Some(&self.defs),
            ));
            vals.push(val);
        }
        let name = name.to_lowercase();
        if !functions::is_agg_func(&name) {
            // rungen reports the unknown function.
            return exprs;
        }
        if let Err(err) = functions::agg_check_params(&name, &vals) {
            let loc = params.first().map(|p| p.loc()).unwrap_or(n);
            self.error(loc, err);
            return vec![sem::Expr::bad()];
        }
        exprs
    }

    pub fn sem_type(&mut self, typ: &ast::Type) -> (sem::Expr, Type) {
        match self.lookup_ast_type(typ) {
            Ok(id) => (
                sem::Expr::Type(sem::TypeExpr {
                    node: typ.loc(),
                    id,
                }),
                Type::TYPE,
            ),
            Err(err) => {
                // Try looking in the input for named types which did not resolve.
                if let ast::Type::TypeRef(r) = typ
                    && let Some(named) = self.sctx.lookup_by_name(&r.name)
                {
                    let local = self
                        .defs
                        .translate_type(&named)
                        .expect("translate named type");
                    return (
                        sem::Expr::Type(sem::TypeExpr {
                            node: typ.loc(),
                            id: local.type_id(),
                        }),
                        Type::TYPE,
                    );
                }
                self.error(typ.loc(), err);
                (sem::Expr::bad(), self.unknown())
            }
        }
    }

    fn array_elems(
        &mut self,
        elems: &[ast::ArrayElem],
        in_type: &Type,
    ) -> (Vec<sem::ArrayElem>, Type) {
        let mut out = Vec::new();
        let mut types = Vec::new();
        for elem in elems {
            match elem {
                ast::ArrayElem::SpreadElem(elem) => {
                    let (x, elem_type) = self.expr(&elem.expr, in_type);
                    out.push(sem::ArrayElem::Spread(sem::SpreadElem {
                        node: elem.loc,
                        expr: x,
                    }));
                    let spread_type = match &elem_type {
                        Type::Array(a) => a.wrapped().clone(),
                        _ => self.unknown(),
                    };
                    types.push(spread_type);
                }
                ast::ArrayElem::ExprElem(elem) => {
                    let (x, elem_type) = self.expr(&elem.expr, in_type);
                    self.ck_result(elem.expr.loc(), &elem_type);
                    out.push(sem::ArrayElem::Expr(sem::ExprElem {
                        node: elem.loc,
                        expr: x,
                    }));
                    // A none element is dropped from the array at runtime so it
                    // doesn't contribute to the element type.
                    if !is_none_type(&elem_type) {
                        types.push(elem_type);
                    }
                }
            }
        }
        let typ = self.ck_fuse(&types);
        (out, typ)
    }

    pub fn fstring_expr(&mut self, f: &ast::FStringExpr, in_type: &Type) -> (sem::Expr, Type) {
        if f.elems.is_empty() {
            return (self.literal_string(f.loc, ""), Type::STRING);
        }
        let mut out: Option<sem::Expr> = None;
        for elem in &f.elems {
            let e = match elem {
                ast::FStringElem::FStringExprElem(elem) => {
                    let (x, _) = self.expr(&elem.expr, in_type);
                    sem::new_cast(f.loc, x, &Type::STRING, Some(&self.defs))
                }
                ast::FStringElem::FStringTextElem(elem) => {
                    self.literal_string(elem.loc, &elem.text)
                }
            };
            out = Some(match out {
                None => e,
                Some(o) => sem::new_call(f.loc, "concat", vec![o, e]),
            });
        }
        (out.expect("fstring"), Type::STRING)
    }

    pub fn subquery_expr(
        &mut self,
        n: Node,
        array: bool,
        materialized: bool,
        ast_body: &[ast::Op],
        in_type: &Type,
    ) -> (sem::SubqueryExpr, Type) {
        let in_type = if materialized {
            Type::NULL
        } else {
            in_type.clone()
        };
        // We pass inType in whether or not it's correlated since an uncorrelated
        // subquery will just ignore it.
        let (mut body, mut out_type) = self.with_in_body(false, |t| t.seq(ast_body, in_type));
        if materialized {
            body = self.subquery_materialized_scan(n, true, body, Some(out_type.clone()));
        }
        if !array && self.sql_scope().is_some() {
            // SQL expects a record with a single column result.
            let (b, t) = self.scalar_subquery_check(n, body, &out_type);
            body = b;
            out_type = t;
        }
        self.new_subquery_expr(n, array, materialized, body, &out_type)
    }

    /// newSubqueryExpr returns a subquery expression for body, whose output has
    /// type outType.
    pub fn new_subquery_expr(
        &mut self,
        n: Node,
        array: bool,
        materialized: bool,
        body: sem::Seq,
        out_type: &Type,
    ) -> (sem::SubqueryExpr, Type) {
        let mut body = body;
        let mut materialized = materialized;
        if !is_correlated(&body) {
            let single_scan = matches!(sem::flat(&body)[..], [sem::Op::MaterializedScan(_)]);
            if !materialized && !single_scan {
                body = self.subquery_materialized_scan(n, false, body, Some(out_type.clone()));
            }
            materialized = true;
        }
        let e = sem::SubqueryExpr {
            node: n,
            array,
            materialized,
            sql: self.sql_scope().is_some(),
            body,
        };
        let typ = self.ck_subquery(&e, out_type);
        (e, typ)
    }

    fn scalar_subquery_check(
        &mut self,
        n: Node,
        seq: sem::Seq,
        this_type: &Type,
    ) -> (sem::Seq, Type) {
        let this = || sem::new_this(n, Vec::new());
        let len_call = sem::Expr::Call(sem::CallExpr {
            node: n,
            tag: "len".into(),
            args: vec![this()],
        });
        let len_cond = sem::Expr::Binary(sem::BinaryExpr {
            node: n,
            op: "==".into(),
            lhs: Box::new(len_call),
            rhs: Box::new(sem::new_literal(
                n,
                &Value::Int64(1),
                &Type::INT64,
                Some(&self.defs),
            )),
        });
        let index_expr = sem::Expr::Index(sem::IndexExpr {
            node: n,
            expr: Box::new(this()),
            index: Box::new(sem::new_literal(
                n,
                &Value::Int64(0),
                &Type::INT64,
                Some(&self.defs),
            )),
            base1: false,
        });
        let inner_cond = sem::Expr::Cond(sem::CondExpr {
            node: n,
            cond: Box::new(len_cond),
            then: Box::new(index_expr),
            else_: Some(Box::new(sem::new_structured_error(
                n,
                "subquery expression cannot have multiple columns",
                this(),
            ))),
        });
        let is_err_cond = sem::Expr::Call(sem::CallExpr {
            node: n,
            tag: "is_error".into(),
            args: vec![this()],
        });
        let outer_cond = sem::Expr::Cond(sem::CondExpr {
            node: n,
            cond: Box::new(is_err_cond),
            then: Box::new(this()),
            else_: Some(Box::new(inner_cond)),
        });
        let typ = self.ck_expr(this_type, &outer_cond);
        let mut seq = seq;
        seq.push(sem::Op::Values(sem::ValuesOp {
            node: n,
            exprs: vec![outer_cond],
        }));
        (seq, typ)
    }

    fn match_expr(&mut self, e: &ast::MatchExpr, in_type: &Type) -> (sem::Expr, Type) {
        let (expr, expr_type) = self.expr(&e.expr, in_type);
        let named = e.name.is_some() || !e.with.is_empty();
        let mut match_name = String::new();
        let mut withs = Vec::new();
        let mut with_types = Vec::new();
        if named {
            let mut names = HashMap::new();
            match_name = self.assigned_field_name("match", e.name.as_ref(), &e.expr, &mut names);
            for a in &e.with {
                let name = self.assigned_field_name("match", a.lhs.as_ref(), &a.rhs, &mut names);
                let (val, typ) = self.expr(&a.rhs, in_type);
                withs.push(sem::FieldElem {
                    node: a.rhs.loc(),
                    name,
                    value: val,
                });
                with_types.push(typ);
            }
        }
        let mut cases = Vec::new();
        let mut targets = Vec::new();
        let mut types = Vec::new();
        for c in &e.cases {
            let (typ_expr, _) = self.sem_type(&c.typ);
            let target = self.ck_type_of_type_expr(&typ_expr);
            // The asserted value has the case's type since the case matched.
            let asserted = target.clone().unwrap_or_else(|| self.unknown());
            let assert = sem::Expr::TypeAssert(sem::TypeAssertExpr {
                node: e.loc,
                expr: Box::new(expr.clone()),
                typ: Box::new(typ_expr.clone()),
            });
            let (input, in_t) = self.match_input(
                e.loc,
                named,
                &match_name,
                &withs,
                &with_types,
                assert,
                asserted,
            );
            let (arm, arm_type) = self.expr(&c.expr, &in_t);
            cases.push(sem::MatchCase {
                typ: typ_expr,
                input,
                expr: arm,
            });
            targets.push(target);
            types.push(arm_type);
        }
        let mut else_expr = None;
        let mut else_input = None;
        if let Some(x) = &e.else_ {
            let (ei, in_t) = self.match_input(
                e.loc,
                named,
                &match_name,
                &withs,
                &with_types,
                expr.clone(),
                expr_type.clone(),
            );
            let (ee, else_type) = self.expr(x, &in_t);
            else_input = Some(Box::new(ei));
            else_expr = Some(Box::new(ee));
            types.push(else_type);
        }
        let has_else = else_expr.is_some();
        let out = sem::Expr::Match(sem::MatchExpr {
            node: e.loc,
            expr: Box::new(expr),
            cases,
            else_: else_expr,
            else_input,
        });
        let typ = self.ck_match_type(&expr_type, &targets, &types, has_else);
        (out, typ)
    }

    #[allow(clippy::too_many_arguments)]
    fn match_input(
        &mut self,
        n: Node,
        named: bool,
        match_name: &str,
        withs: &[sem::FieldElem],
        with_types: &[Type],
        val: sem::Expr,
        typ: Type,
    ) -> (sem::Expr, Type) {
        if !named {
            return (val, typ);
        }
        let mut elems = vec![sem::RecordElem::Field(sem::FieldElem {
            node: n,
            name: match_name.to_string(),
            value: val,
        })];
        let mut fields = vec![Field::new(match_name, typ)];
        for (k, w) in withs.iter().enumerate() {
            elems.push(sem::RecordElem::Field(w.clone()));
            fields.push(Field::new(w.name.clone(), with_types[k].clone()));
        }
        let rec = sem::Expr::Record(sem::RecordExpr { node: n, elems });
        match self.sctx.lookup_type_record(fields) {
            Ok(t) => (rec, t),
            Err(_) => (rec, self.unknown()),
        }
    }

    /// assignedFieldName returns the name of a field of a record built by a named
    /// match or unnest for the assignment of rhs to lhs.
    pub fn assigned_field_name(
        &mut self,
        op: &str,
        lhs: Option<&ast::Expr>,
        rhs: &ast::Expr,
        names: &mut HashMap<String, bool>,
    ) -> String {
        let mut name = derive_name_from_expr(rhs);
        if let Some(lhs) = lhs {
            match lhs {
                ast::Expr::IDExpr(id) if id.id.name != "this" => name = id.id.name.clone(),
                _ => self.error(
                    lhs.loc(),
                    format!("{op}: left-hand side of := must be a field name"),
                ),
            }
        }
        if names.get(&name).copied().unwrap_or(false) {
            self.error(
                rhs.loc(),
                format!("{op}: duplicate field name {}", quote(&name)),
            );
        }
        names.insert(name.clone(), true);
        name
    }
}

fn primitive_type(name: &str) -> Type {
    superdb::Primitive::from_name(name)
        .map(Type::Primitive)
        .unwrap_or(Type::NULL)
}

fn array_subquery(elems: &[sem::ArrayElem]) -> Option<sem::SubqueryExpr> {
    if elems.len() == 1
        && let sem::ArrayElem::Expr(elem) = &elems[0]
        && let sem::Expr::Subquery(subquery) = &elem.expr
    {
        let mut q = subquery.clone();
        q.array = true;
        return Some(q);
    }
    None
}

/// Go's `collectRefs`: appends the tables of the ref types that values of
/// type `typ` may be (looking inside named types, unions, and options) to
/// `refs`, and the null and error types, which deref passes through, to
/// `passed`.
fn collect_refs(typ: &Type, refs: &mut Vec<[u8; 16]>, passed: &mut Vec<Type>) {
    match typ {
        Type::Named(n) => collect_refs(n.inner(), refs, passed),
        // E.g., the fused type of a table field that has refs in some rows
        // and is missing in others.
        Type::Super(s) => collect_refs(s.wrapped(), refs, passed),
        Type::Ref(r) => {
            // Go keeps each ref type, so a table with refs of two key
            // types adds its type twice, which fusing ignores.
            if !refs.contains(&r.0) {
                refs.push(r.0);
            }
        }
        Type::Option(o) => collect_refs(o.wrapped(), refs, passed),
        Type::Union(u) => {
            for m in u.iter() {
                collect_refs(m, refs, passed);
            }
        }
        Type::Error(_) => passed.push(typ.clone()),
        _ => {
            if *typ == Type::NULL {
                passed.push(typ.clone());
            }
        }
    }
}

/// Go's `tableRef`: a table argument of get or put resolved at compile
/// time.
struct TableRef {
    id: Uuid,
    /// Branch name or commit ID.
    reference: String,
    /// `reference` is a commit ID.
    is_commit: bool,
    /// `reference`'s commit (the head of the branch or the commit).
    commit: Uuid,
}

/// Go's `keyTypeOf`: the type of the field at `path` in values of type
/// `typ`, or `None` if it can't be determined statically (e.g., `typ` is
/// unknown or isn't a record type).
fn key_type_of(typ: &Type, path: &[String]) -> Option<Type> {
    let mut typ = typ.clone();
    for name in path {
        if has_unknown(&typ) {
            return None;
        }
        let Type::Record(rec) = &typ else {
            return None;
        };
        typ = rec.iter().find(|f| &f.name == name)?.ty.clone();
    }
    if has_unknown(&typ) || matches!(typ, Type::Super(_)) {
        return None;
    }
    Some(typ)
}

/// isOk returns the expression for is_ok(e), i.e., (ok(e) ?? none) != none.
fn is_ok(n: Node, ok_call: sem::Expr, defs: &superdb::Context) -> sem::Expr {
    sem::Expr::Binary(sem::BinaryExpr {
        node: n,
        op: "!=".into(),
        lhs: Box::new(sem::Expr::Binary(sem::BinaryExpr {
            node: n,
            op: "??".into(),
            lhs: Box::new(ok_call),
            rhs: Box::new(sem::new_literal(n, &Value::None, &Type::NONE, Some(defs))),
        })),
        rhs: Box::new(sem::new_literal(n, &Value::None, &Type::NONE, Some(defs))),
    })
}

pub fn is_lval(e: &sem::Expr) -> Option<Vec<String>> {
    match e {
        sem::Expr::Index(e) => is_lval(&e.expr).map(|_| Vec::new()),
        sem::Expr::Dot(e) => {
            let mut path = is_lval(&e.lhs)?;
            path.push(e.rhs.clone());
            Some(path)
        }
        sem::Expr::This(e) => Some(sem::chain_path(&e.chain)),
        _ => None,
    }
}

pub fn derive_name_from_expr(e: &ast::Expr) -> String {
    match e {
        ast::Expr::AggFuncExpr(e) => {
            if let Some(name) = quantile_name(&e.name, &e.params) {
                return name;
            }
            return e.name.clone();
        }
        ast::Expr::CallExpr(e) => {
            if let ast::Expr::FuncNameExpr(f) = &e.func {
                let name = f.name.clone();
                let s = name.to_lowercase();
                if (s == "ok" || s == "is_ok") && !e.args.is_empty() {
                    return derive_name_from_expr(&e.args[0]);
                }
                if e.args.len() > 1
                    && let Some(n) = quantile_name(&name, &e.args[1..])
                {
                    return n;
                }
                return name;
            }
        }
        ast::Expr::BinaryExpr(e) => {
            if let Some(name) = dotted_name(e) {
                return name;
            }
        }
        ast::Expr::DoubleQuoteExpr(e) => {
            if let Some(s) = quote_string(e) {
                return s;
            }
        }
        ast::Expr::IDExpr(e) => {
            if e.id.name == "this" {
                return "that".into();
            }
            return e.id.name.clone();
        }
        _ => {}
    }
    super::sfmt::ast_expr_one_line(e)
}

/// quantileName returns the percentile name for a call to the quantile
/// aggregate function with a literal quantile.
fn quantile_name(name: &str, params: &[ast::Expr]) -> Option<String> {
    if name.to_lowercase() != "quantile" || params.len() != 1 {
        return None;
    }
    let ast::Expr::Primitive(lit) = &params[0] else {
        return None;
    };
    if lit.typ != "float64" && lit.typ != "int64" {
        return None;
    }
    let q: f64 = functions::go_parse_float(&lit.text)?;
    if !(0.0..=1.0).contains(&q) {
        return None;
    }
    // Round away float error, e.g., 0.95*100 is 95.00000000000001.
    let pct = (q * 100.0 * 1e6).round() / 1e6;
    Some(format!(
        "p{}",
        functions::format_float_g(pct).replace('.', "_")
    ))
}

fn dotted_name(e: &ast::BinaryExpr) -> Option<String> {
    if e.op == "??" {
        return Some(derive_name_from_expr(&e.lhs));
    }
    // A field reference with ?. (e.g., a?.b) is named like one with . (b).
    if e.op != "." && e.op != "?." {
        return None;
    }
    let rhs = id_string(&e.rhs)?;
    if id_string(&e.lhs).is_some() {
        return Some(rhs);
    }
    if let ast::Expr::BinaryExpr(lhs) = &e.lhs
        && dotted_name(lhs).is_some()
    {
        return Some(rhs);
    }
    None
}

fn id_string(e: &ast::Expr) -> Option<String> {
    match e {
        ast::Expr::IDExpr(e) => Some(e.id.name.clone()),
        ast::Expr::DoubleQuoteExpr(e) => quote_string(e),
        _ => None,
    }
}

fn quote_string(e: &ast::DoubleQuoteExpr) -> Option<String> {
    match superdb::sup::parse_primitive("string", &e.text).as_ref() {
        Ok(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn is_correlated(seq: &sem::Seq) -> bool {
    // A failed from leaves the subquery empty, and its error reported.  Go
    // indexes the empty seq and panics (see port/DIVERGENCES.md).
    let Some(first) = sem::first_op(seq) else {
        return false;
    };
    match first {
        sem::Op::CommitMetaScan(_)
        | sem::Op::DBMetaScan(_)
        | sem::Op::DeleteScan(_)
        | sem::Op::FileScan(_)
        | sem::Op::HTTPScan(_)
        | sem::Op::MaterializedScan(_)
        | sem::Op::NullScan(_)
        | sem::Op::TableMetaScan(_)
        | sem::Op::TableScan(_) => false,
        sem::Op::Fork(op) => op.paths.iter().any(is_correlated),
        _ => true,
    }
}
