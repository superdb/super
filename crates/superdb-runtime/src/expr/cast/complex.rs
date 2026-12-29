//! Casting to any type, including complex types (Go's
//! `runtime/expr/cast/complex.go`), with Go's `super.BestUnionMatch`
//! (`unionmatch.go`) and `vbuild.MergeSameTypesInDynamic`
//! (`vector/vbuild/merge.go`), which it uses.

use std::collections::HashMap;
use std::sync::Arc;

use superdb::{Field, Type};
use superdb_vector::scode::{self, Builder};
use superdb_vector::types::{OPTION_SOME_TAG, TypeView, view};
use superdb_vector::{
    APPLY_NONE, APPLY_RIP_OPTIONS, APPLY_RIP_UNIONS, Any, Array, Const, Dynamic, Empty, Enum,
    Error as ErrorVec, Map, Missing, Named, NoneVec, Null, OptionVec, Record, StringVec, Super,
    Union, combine, flatten_unions, new_value_builder, normalize_set, pick, push_view_or_const,
    stack, type_at, type_at_is_dynamic, under as vunder, value_at,
};

use crate::context::Context;
use crate::expr::apply_all;
use crate::expr::coerce::{is_float, is_integer};

use super::number::Num;

/// Go's `Cast`: casts `vec` to `typ`, which may be any type.  It is the
/// vector implementation of the sam caster and has the same semantics.
/// Like the sam caster, it expects `vec` to have been defused.
pub fn cast(rctx: &Context, vec: &Any, typ: &Type) -> Any {
    cast_with_options(rctx, vec, typ, Options::default())
}

/// Options that alter the semantics of [`cast`] for loading values into
/// database tables (Go's `Options`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Causes a record field absent from a value to be null rather than
    /// an error when the field's type admits null (i.e., is null or a
    /// union with null), as with the columns of a SQL table.
    pub missing_to_null: bool,
    /// Causes a record with a field not in the target record type to be
    /// an error rather than the field being dropped.
    pub strict: bool,
}

/// Go's `CastWithOptions`: like [`cast`] but with the semantics altered by
/// `opts`.
pub fn cast_with_options(rctx: &Context, vec: &Any, typ: &Type, opts: Options) -> Any {
    let c = ComplexCaster { rctx, opts };
    c.cast(vec, typ)
}

struct ComplexCaster<'a> {
    rctx: &'a Context,
    opts: Options,
}

impl ComplexCaster<'_> {
    fn sctx(&self) -> &superdb::Context {
        &self.rctx.sctx
    }

    /// Go's `cast`: casts `vec`, which may be a union or a dynamic, by
    /// casting each of its values of a single type.
    fn cast(&self, vec: &Any, to: &Type) -> Any {
        // Casts of nested values recurse as deeply as the values nest.
        stack::grow(|| {
            apply_all(
                APPLY_RIP_UNIONS | APPLY_RIP_OPTIONS,
                |vecs| self.cast_one(&vecs[0], to),
                vec![vec.clone()],
            )
        })
    }

    /// Go's `castOne`: casts `vec`, whose values are of a single type, to
    /// `to`.
    fn cast_one(&self, vec: &Any, to: &Type) -> Any {
        let sctx = self.sctx();
        let n = vec.len();
        if n == 0 {
            return Empty::new(to.clone()).into();
        }
        if let Any::Const(c) = vec {
            return const_of(sctx, &self.cast(&c.any, to), n);
        }
        if let Type::Option(inner) = to {
            return self.to_option(vec, to, inner);
        }
        let from = vec.typ();
        if from == *to {
            return vec.clone();
        } else if from.under() == to.under() {
            // The types have the same underlying type.
            return retype(vec, to);
        } else if from == Type::NULL && !is_super_all(to) {
            // null cast to any is a super value below, as with upcast.
            return Union::new_of_one(sctx.nullable(to), Null::new(n).into()).into();
        } else if from == Type::MISSING {
            // Casting missing is an error except to a union with a
            // missing member, which is handled by to_union below.
            if !union_has(to, &Type::MISSING) {
                return self.missing_error(n);
            }
        } else if from == Type::NONE {
            // Casting none to a non-option type T is shorthand for casting
            // it to option(T) except for a union with a none member, which
            // is handled by to_union below, and a named option type, which
            // is handled by to_option below.  Since option(missing) isn't a
            // type, casting none to missing is an error.
            if *to.under() == Type::NONE {
                return NoneVec::new(n).into();
            }
            if *to.under() == Type::MISSING {
                return self.error(vec, &Type::MISSING);
            }
            if !matches!(to.under(), Type::Option(_)) && !union_has(to, &Type::NONE) {
                return OptionVec::new_none(sctx.lookup_type_option(to), n).into();
            }
        }
        match view(to) {
            TypeView::Record(_) => self.to_record(vec, to),
            TypeView::Array(inner) | TypeView::Set(inner) => self.to_list(vec, to, inner),
            TypeView::Map(..) => self.to_map(vec, to),
            TypeView::Union(_) => self.to_union(vec, to),
            TypeView::Error(inner) => self.wrap(&self.cast(vec, inner), inner, |vec| {
                ErrorVec::new(to.clone(), vec).into()
            }),
            TypeView::Named(_, inner) => self.wrap(&self.cast(vec, inner), inner, |vec| {
                Named::new(to.clone(), vec).into()
            }),
            // A vector of a ref type is a named vector of the ref type.
            TypeView::Ref(_, inner) => self.wrap(&self.cast(vec, inner), inner, |vec| {
                Named::new(to.clone(), vec).into()
            }),
            TypeView::Super(inner) => {
                if *inner != Type::ALL {
                    return self.error(vec, to);
                }
                // The values of a super(all) are the encoded values of
                // their subtypes.
                let subtypes = vec![from.clone(); n as usize];
                let mut b = new_value_builder(&Type::ALL);
                let mut sb = Builder::new();
                for i in 0..n {
                    sb.truncate();
                    vec.serialize(&mut sb, i);
                    b.write(scode::body(sb.bytes()));
                }
                Super::new(sctx, to.clone(), b.build(sctx), &subtypes).into()
            }
            TypeView::Decimal => self.not_implemented(vec, to),
            TypeView::Primitive(_) if superdb_vector::types::is_unimplemented(to) => {
                self.not_implemented(vec, to)
            }
            TypeView::Enum(_) => self.to_enum(vec, to),
            _ => super::to(self.rctx, vec, to),
        }
    }

    fn not_implemented(&self, vec: &Any, to: &Type) -> Any {
        let msg = format!(
            "cannot cast to {}: type not yet implemented",
            superdb::sup::format_type(to)
        );
        ErrorVec::new_wrapped(self.sctx(), &msg, vec).into()
    }

    /// Go's `wrap`: applies `f` to the values of `vec` of type `typ`,
    /// leaving the others (e.g., errors from a failed cast) as is.
    fn wrap(&self, vec: &Any, typ: &Type, f: impl Fn(Any) -> Any) -> Any {
        apply_all(
            APPLY_NONE,
            |vecs| {
                if vecs[0].typ() != *typ {
                    return vecs[0].clone();
                }
                f(vecs[0].clone())
            },
            vec![vec.clone()],
        )
    }

    /// Go's `toOption`.
    fn to_option(&self, vec: &Any, to: &Type, inner: &Type) -> Any {
        let n = vec.len();
        let mut vec = vec.clone();
        if let Any::Option(o) = vunder(&vec) {
            // vec is a pure some or a pure none since cast rips options.
            if let Any::None(_) = o.any {
                return OptionVec::new_none(to.clone(), n).into();
            }
            vec = o.any.clone();
        }
        let from = vec.typ();
        let from = from.under();
        if *from == Type::NONE || *from == Type::MISSING {
            // Casting none or missing (e.g., from a field of type
            // T|missing) to an option type yields that option's none.
            return OptionVec::new_none(to.clone(), n).into();
        }
        if *from == Type::NULL && !admits_null(inner) {
            // Casting null to an option type whose type doesn't admit
            // null yields the option's none.  (Otherwise, null is cast to
            // the option's type, as for any other value.)
            return OptionVec::new_none(to.clone(), n).into();
        }
        apply_all(
            APPLY_NONE,
            |vecs| {
                let vec = &vecs[0];
                let typ = vec.typ();
                if typ == *inner {
                    return OptionVec::new_some(to.clone(), vec.clone()).into();
                }
                if has_error(&typ) {
                    // As with the sam caster, a cast that failed (in part)
                    // isn't an option.
                    return vec.clone();
                }
                match self.sctx().try_lookup_type_option(&typ) {
                    Ok(option_type) => OptionVec::new_some(option_type, vec.clone()).into(),
                    Err(_) => vec.clone(),
                }
            },
            vec![self.cast(&vec, inner)],
        )
    }

    fn missing_error(&self, n: u32) -> Any {
        ErrorVec::new_string(self.sctx(), "cannot cast missing (consider ??)", n).into()
    }

    fn error(&self, vec: &Any, to: &Type) -> Any {
        let msg = format!("cannot cast to {}", superdb::sup::format_type(to));
        ErrorVec::new_wrapped(self.sctx(), &msg, vec).into()
    }

    /// Go's `toEnum`.
    fn to_enum(&self, vec: &Any, to: &Type) -> Any {
        let sctx = self.sctx();
        if vec.typ().id() != Type::STRING.id() {
            return ErrorVec::new_wrapped(sctx, "cannot cast to enum", vec).into();
        }
        let TypeView::Enum(symbols) = view(to) else {
            unreachable!("to_enum of a type that isn't an enum")
        };
        let mut selectors = Vec::new();
        let mut errs = Vec::new();
        let mut b = Builder::new();
        for i in 0..vec.len() {
            let (_, body) = value_at(&mut b, vec, i);
            match symbols.iter().position(|s| s.as_bytes() == body) {
                Some(selector) => selectors.push(selector as u64),
                None => errs.push(i),
            }
        }
        let nsel = selectors.len();
        let out: Any = Enum::new(to.clone(), selectors).into();
        if errs.is_empty() {
            return out;
        }
        let msg = format!("no such symbol in {}", superdb::sup::format_type(to));
        let err_vec: Any = ErrorVec::new_wrapped(sctx, &msg, &pick(vec, &errs)).into();
        if nsel == 0 {
            return err_vec;
        }
        combine(&out, &errs, err_vec)
    }

    /// Go's `toRecord`.
    fn to_record(&self, vec: &Any, to: &Type) -> Any {
        let sctx = self.sctx();
        let to_fields = record_fields(to);
        let uvec = under(vec);
        let Any::Record(rec) = &uvec else {
            if let Any::Map(m) = &uvec
                && is_string_key_type(map_types(&m.typ).0)
            {
                return self.map_to_record(vec, m, to);
            }
            return self.error(vec, to);
        };
        let n = rec.len();
        let rec_fields = record_fields(&rec.typ);
        if self.opts.strict {
            for (k, f) in rec_fields.iter().enumerate() {
                if !to_fields.iter().any(|t| t.name == f.name) && !is_missing(&rec.fields[k]) {
                    let msg = format!(
                        "cannot cast to {}: no field {} in type",
                        superdb::sup::format_type(to),
                        superdb::sup::quoted_name(&f.name)
                    );
                    return ErrorVec::new_wrapped(sctx, &msg, vec).into();
                }
            }
        }
        if to_fields.is_empty() {
            return Record::new(to.clone(), Vec::new(), n).into();
        }
        let mut fields = Vec::with_capacity(to_fields.len());
        for f in to_fields {
            let Some(k) = rec_fields.iter().position(|r| r.name == f.name) else {
                fields.push(self.absent_field(f, n));
                continue;
            };
            let field = &rec.fields[k];
            if is_missing(field) {
                // A field of type missing is absent (but a missing value
                // of a union type like T|missing is cast like any other
                // value).
                fields.push(self.absent_field(f, n));
                continue;
            }
            fields.push(self.cast(field, &f.ty));
        }
        self.build_record(to, fields)
    }

    /// Go's `buildRecord`: the record of type `to` with the cast field
    /// values in `fields`, whose types may differ from the types of the
    /// fields of `to` (e.g., for an error from a failed cast).
    fn build_record(&self, to: &Type, fields: Vec<Any>) -> Any {
        let to_fields = record_fields(to);
        apply_all(
            APPLY_NONE,
            |vecs| {
                let mut typ = to.clone();
                if vecs.iter().zip(to_fields).any(|(vec, f)| vec.typ() != f.ty) {
                    let fields = vecs
                        .iter()
                        .zip(to_fields)
                        .map(|(vec, f)| Field::new(f.name.clone(), vec.typ()))
                        .collect();
                    typ = self.sctx().must_lookup_type_record(fields);
                }
                Record::new(typ, vecs.to_vec(), vecs[0].len()).into()
            },
            fields,
        )
    }

    /// Go's `absentField`: the value of field `f` for `n` records that
    /// don't have the field, which is the none of an option, null if the
    /// missing_to_null option is set and the field's type admits null, or
    /// else an error.
    fn absent_field(&self, f: &Field, n: u32) -> Any {
        if let Type::Option(_) = f.ty {
            return OptionVec::new_none(f.ty.clone(), n).into();
        }
        if f.ty.is_option_type() {
            // A named option type: cast none to it for its none.
            return self.cast(&NoneVec::new(n).into(), &f.ty);
        }
        if self.opts.missing_to_null {
            if f.ty == Type::NULL {
                return Null::new(n).into();
            }
            if let Some(tag) = f.ty.union_tag(&Type::NULL) {
                return self.union_of(&Null::new(n).into(), &f.ty, tag);
            }
        }
        let msg = format!("no such field {}", superdb::sup::quoted_name(&f.name));
        ErrorVec::new_string(self.sctx(), &msg, n).into()
    }

    /// Go's `toList`.
    fn to_list(&self, vec: &Any, to: &Type, to_inner: &Type) -> Any {
        let sctx = self.sctx();
        let uvec = under(vec);
        let (offsets, vals) = match &uvec {
            Any::Array(a) => (&a.offsets, &a.values),
            Any::Set(s) => (&s.offsets, &s.values),
            _ => return self.error(vec, to),
        };
        let elems = Elems::new(self.cast(vals, to_inner));
        let is_set = matches!(to, Type::Set(_));
        if elems.tags.is_none() && elems.pieces[0].typ() == *to_inner {
            // Every element was cast to to_inner.
            return new_list(to, offsets.clone(), elems.pieces[0].clone());
        }
        let mut groups: HashMap<String, usize> = HashMap::new();
        let mut order: Vec<ListGroup> = Vec::new();
        let mut row_groups = vec![0u32; offsets.len() - 1];
        for (row, g) in row_groups.iter_mut().enumerate() {
            let (lo, hi) = (offsets[row], offsets[row + 1]);
            let key = elems.key(lo, hi);
            let tag = *groups.entry(key).or_insert_with(|| {
                order.push(ListGroup {
                    index: Vec::new(),
                    offsets: vec![0],
                });
                order.len() - 1
            });
            let grp = &mut order[tag];
            grp.index.extend(lo..hi);
            grp.offsets.push(grp.index.len() as u32);
            *g = tag as u32;
        }
        let mut outs = Vec::with_capacity(order.len());
        for g in order {
            let out = if g.index.is_empty() {
                // As with the sam caster, empty containers have the target
                // type.
                new_list(to, g.offsets, Empty::new(to_inner.clone()).into())
            } else {
                let (inner, vals) = elems.build(sctx, &g.index);
                let mut typ = to.clone();
                if inner != *to_inner {
                    typ = if is_set {
                        sctx.lookup_type_set(&inner)
                    } else {
                        sctx.lookup_type_array(&inner)
                    };
                }
                new_list(&typ, g.offsets, vals)
            };
            outs.push(out);
        }
        if outs.len() == 1 {
            return outs.pop().unwrap();
        }
        Dynamic::new(row_groups, outs).into()
    }

    /// Go's `toMap`.
    fn to_map(&self, vec: &Any, to: &Type) -> Any {
        let sctx = self.sctx();
        let (key_type, val_type) = map_types(to);
        let uvec = under(vec);
        let Any::Map(m) = &uvec else {
            if let Any::Record(rec) = &uvec
                && *key_type.under() == Type::STRING
            {
                return self.record_to_map(rec, to);
            }
            return self.error(vec, to);
        };
        let keys = Elems::new(self.cast(&m.keys, key_type));
        let vals = Elems::new(self.cast(&m.values, val_type));
        if keys.tags.is_none()
            && vals.tags.is_none()
            && keys.pieces[0].typ() == *key_type
            && vals.pieces[0].typ() == *val_type
        {
            // Every key and value was cast to the target types.
            let out = Map::new(
                to.clone(),
                m.offsets.clone(),
                keys.pieces[0].clone(),
                vals.pieces[0].clone(),
            );
            return self.normalize_map(&out.into());
        }
        let mut groups: HashMap<String, usize> = HashMap::new();
        let mut order: Vec<ListGroup> = Vec::new();
        let mut row_groups = vec![0u32; m.offsets.len() - 1];
        for (row, g) in row_groups.iter_mut().enumerate() {
            let (lo, hi) = (m.offsets[row], m.offsets[row + 1]);
            let key = format!("{}/{}", keys.key(lo, hi), vals.key(lo, hi));
            let tag = *groups.entry(key).or_insert_with(|| {
                order.push(ListGroup {
                    index: Vec::new(),
                    offsets: vec![0],
                });
                order.len() - 1
            });
            let grp = &mut order[tag];
            grp.index.extend(lo..hi);
            grp.offsets.push(grp.index.len() as u32);
            *g = tag as u32;
        }
        let mut outs = Vec::with_capacity(order.len());
        for g in order {
            let out = if g.index.is_empty() {
                Map::new(
                    to.clone(),
                    g.offsets,
                    Empty::new(key_type.clone()).into(),
                    Empty::new(val_type.clone()).into(),
                )
                .into()
            } else {
                let (kt, key_vals) = keys.build(sctx, &g.index);
                let (vt, val_vals) = vals.build(sctx, &g.index);
                let mut typ = to.clone();
                if kt != *key_type || vt != *val_type {
                    typ = sctx.lookup_type_map(&kt, &vt);
                }
                self.normalize_map(&Map::new(typ, g.offsets, key_vals, val_vals).into())
            };
            outs.push(out);
        }
        if outs.len() == 1 {
            return outs.pop().unwrap();
        }
        Dynamic::new(row_groups, outs).into()
    }

    /// Go's `normalizeMap`: normalizes the body of each value of `vec`, a
    /// map vector, since casting the keys may change their order or make
    /// them equal.
    fn normalize_map(&self, vec: &Any) -> Any {
        let mut b = new_value_builder(&vec.typ());
        let mut sb = Builder::new();
        for i in 0..vec.len() {
            sb.truncate();
            vec.serialize(&mut sb, i);
            b.write(&scode::normalize_map(scode::body(sb.bytes())));
        }
        b.build(self.sctx())
    }

    /// Go's `toUnion`.
    fn to_union(&self, vec: &Any, to: &Type) -> Any {
        let types = union_members(to);
        let from = vec.typ();
        let Some(tag) = best_union_tag(&from, to) else {
            // A value that isn't a member of the union may be a member of
            // a member that is itself a (named) union, e.g., int64 cast to
            // U|bool where U is int64|string.
            if let Some(tag) = nested_union_tag(&from, types, 0) {
                return self.union_of(&self.cast(vec, &types[tag]), to, tag);
            }
            // A value is cast to a union of a single type and missing or
            // null (e.g., T|missing as generated by infer or T|null as with
            // a SQL column) by casting it to the single type.
            if let Some(inner) = singleton_union_nullish(types) {
                return apply_all(
                    APPLY_RIP_UNIONS,
                    |vecs| {
                        let vec = &vecs[0];
                        match best_union_tag(&vec.typ(), to) {
                            Some(tag) => self.union_of(vec, to, tag),
                            None => vec.clone(),
                        }
                    },
                    vec![self.cast(vec, inner)],
                );
            }
            let Some(tag) = best_union_match(&from, types) else {
                return self.to_union_fit(vec, to);
            };
            return self.union_of(&self.cast(vec, &types[tag]), to, tag);
        };
        self.union_of(vec, to, tag)
    }

    /// Casts `vec`, whose type isn't a member of the union `to` and
    /// matches no member structurally, value by value to the member the
    /// value fits best.  A value fits a member if its cast to the member
    /// succeeds.  A value that fits one member goes in it.  One that fits
    /// several goes in the best of those of its own kind (see [`Fit`]), the
    /// first if there are several, and is an error if there are none.  An
    /// error type is never fit by a cast, since a failed cast is an error
    /// too.  (Go returns an error for every value here; see "cast: best
    /// fit in a union" in port/DIVERGENCES.md.)
    fn to_union_fit(&self, vec: &Any, to: &Type) -> Any {
        let types = union_members(to);
        let n = vec.len();
        // The casts run in a probe, so a value whose cast to one member
        // isn't ported (e.g., a string in a time format dateparse doesn't
        // have yet) doesn't fit that member, rather than failing the query.
        let probe = self.rctx.probe();
        let prober = ComplexCaster {
            rctx: &probe,
            opts: self.opts,
        };
        // With the strict option (a table's type), a record, array, set
        // or map fits only a member of a complex type: formatting it as a
        // string would get around the strictness that rejects, say, a
        // record with a field the table's type doesn't have ("cast: best
        // fit in a union" in port/DIVERGENCES.md).
        let strict_complex = self.opts.strict && is_container(vec.typ().under());
        // The members that may be the best fit come first, so the casts to
        // the others can be skipped once every value has its member.
        let from = vec.typ();
        let mut members: Vec<(Fit, usize)> = types
            .iter()
            .enumerate()
            .filter(|(_, typ)| {
                !matches!(typ.under(), Type::Error(_))
                    && !(strict_complex && !is_container(typ.under()))
            })
            .map(|(tag, typ)| (Fit::best_possible(&from, typ, 0), tag))
            .collect();
        members.sort();
        const MANY: usize = usize::MAX;
        let mut casts: Vec<Option<Any>> = vec![None; types.len()];
        // The best fit of each value so far and its member's tag, which is
        // MANY if the value fits several members but none of its own kind.
        let mut best = vec![(Fit::No, MANY); n as usize];
        for (possible, tag) in members {
            if best
                .iter()
                .all(|b| b.0 < Fit::Other && *b < (possible, tag))
            {
                break;
            }
            let member = types[tag].under();
            let cast = prober.cast(vec, &types[tag]);
            let mixed = type_at_is_dynamic(&cast);
            if !mixed && *cast.typ().under() != *member {
                continue;
            }
            for (i, b) in best.iter_mut().enumerate() {
                let i = i as u32;
                if possible == Fit::Other && (b.0 < Fit::Other || *b == (Fit::Other, MANY)) {
                    // Another fit makes no difference.
                    continue;
                }
                if mixed && *type_at(&cast, i).under() != *member {
                    continue;
                }
                let fit = match possible {
                    Fit::Other => Fit::Other,
                    _ => Fit::of(vec, &cast, i, possible),
                };
                if fit == Fit::Other && b.0 == Fit::Other {
                    b.1 = MANY;
                } else {
                    *b = (*b).min((fit, tag));
                }
            }
            casts[tag] = Some(cast);
        }
        self.rctx.unsupported_in(&probe);
        // A string whose cast to a timestamp isn't ported (dateparse
        // doesn't have its layout yet) may or may not fit a timestamp
        // member, so which members it fits isn't known: it's an error, as
        // in Go, rather than a pick that might be wrong.
        if *from.under() == Type::STRING && types.iter().any(|t| *t.under() == Type::TIMESTAMP) {
            let mut sb = Builder::new();
            for (i, b) in best.iter_mut().enumerate() {
                if b.0 == Fit::Other
                    && b.1 != MANY
                    && unported_time(value_at(&mut sb, vec, i as u32).1)
                {
                    b.1 = MANY;
                }
            }
        }
        let mut rows: Vec<Vec<u32>> = vec![Vec::new(); types.len()];
        let mut errs = Vec::new();
        for (i, &(_, tag)) in best.iter().enumerate() {
            match tag {
                MANY => errs.push(i as u32),
                tag => rows[tag].push(i as u32),
            }
        }
        if errs.len() == n as usize {
            return self.error(vec, to);
        }
        let vals = types
            .iter()
            .zip(&casts)
            .zip(&rows)
            .map(|((typ, cast), rows)| {
                let Some(cast) = cast.as_ref().filter(|_| !rows.is_empty()) else {
                    return Empty::new(typ.clone()).into();
                };
                let vec = pick(cast, rows);
                match &vec {
                    // The picked values are all of the member's
                    // underlying type, which may still span pieces (e.g.,
                    // named and unnamed).
                    Any::Dynamic(d) if d.values.len() == 1 => retype(&d.values[0], typ),
                    Any::Dynamic(_) => {
                        let mut b = new_value_builder(typ);
                        let mut sb = Builder::new();
                        for i in 0..vec.len() {
                            sb.truncate();
                            vec.serialize(&mut sb, i);
                            b.write(scode::body(sb.bytes()));
                        }
                        b.build(self.sctx())
                    }
                    _ => retype(&vec, typ),
                }
            })
            .collect();
        let tags = best
            .iter()
            .filter(|b| b.1 != MANY)
            .map(|b| b.1 as u32)
            .collect();
        let union: Any = Union::new(to.clone(), tags, vals).into();
        if errs.is_empty() {
            return union;
        }
        let tags = best.iter().map(|b| u32::from(b.1 == MANY)).collect();
        Dynamic::new(tags, vec![union, self.error(&pick(vec, &errs), to)]).into()
    }

    /// Go's `unionOf`: the values of `vec` as values of the union type
    /// `to` with the tag `tag`.  Values of `vec` not of the tag's type
    /// (e.g., errors from a failed cast) are left as is.
    fn union_of(&self, vec: &Any, to: &Type, tag: usize) -> Any {
        let types = union_members(to);
        let member = &types[tag];
        apply_all(
            APPLY_NONE,
            |vecs| {
                let vec = &vecs[0];
                if *vec.typ().under() != *member.under() {
                    return vec.clone();
                }
                let vec = retype(vec, member);
                let tags = vec![tag as u32; vec.len() as usize];
                let vals = types
                    .iter()
                    .enumerate()
                    .map(|(k, typ)| {
                        if k == tag {
                            vec.clone()
                        } else {
                            Empty::new(typ.clone()).into()
                        }
                    })
                    .collect();
                Union::new(to.clone(), tags, vals).into()
            },
            vec![vec.clone()],
        )
    }

    /// Go's `recordToMap`: casts `rec` to the map type `to`, whose key type
    /// is string, with an entry for each field of `rec` whose key is the
    /// field's name and whose value is the field's value cast to the map's
    /// value type.  An absent optional field or a field of type missing has
    /// no entry.
    fn record_to_map(&self, rec: &Record, to: &Type) -> Any {
        let sctx = self.sctx();
        let (key_type, val_type) = map_types(to);
        let n = rec.len();
        let rec_fields = record_fields(&rec.typ);
        // For each field, vals is its present values and present tells
        // whether each row has the field (or is None if every row does).
        let mut vals: Vec<Option<Any>> = vec![None; rec.fields.len()];
        let mut present: Vec<Option<Vec<bool>>> = vec![None; rec.fields.len()];
        for (k, f) in rec.fields.iter().enumerate() {
            if is_missing(f) {
                // A field of type missing is absent and has no entry (as
                // when casting a record to a record).
                continue;
            }
            vals[k] = Some(f.clone());
            let pushed = push_view_or_const(f);
            let Any::Option(o) = vunder(&pushed) else {
                continue;
            };
            let mut p = vec![false; n as usize];
            match &o.any {
                Any::None(_) => vals[k] = None,
                Any::Dynamic(d) => {
                    for (i, &tag) in d.tags.iter().enumerate() {
                        p[i] = tag == OPTION_SOME_TAG;
                    }
                    vals[k] = Some(d.values[OPTION_SOME_TAG as usize].clone());
                }
                any => {
                    p.iter_mut().for_each(|p| *p = true);
                    vals[k] = Some(any.clone());
                }
            }
            present[k] = Some(p);
        }
        let mut offsets = vec![0u32];
        let mut keys = StringVec::new_empty(0);
        let mut tags = Vec::new();
        for i in 0..n as usize {
            for (k, f) in rec_fields.iter().enumerate() {
                if vals[k].is_none() || present[k].as_ref().is_some_and(|p| !p[i]) {
                    continue;
                }
                keys.append(&f.name);
                tags.push(k as u32);
            }
            offsets.push(tags.len() as u32);
        }
        if tags.is_empty() {
            return Map::new(
                to.clone(),
                offsets,
                Empty::new(key_type.clone()).into(),
                Empty::new(val_type.clone()).into(),
            )
            .into();
        }
        let vals = vals
            .into_iter()
            // The values of a dynamic must be non-nil.
            .map(|v| v.unwrap_or_else(|| Empty::new(Type::NULL).into()))
            .collect();
        let d = flatten_unions(&Arc::new(Dynamic::new(tags, vals)));
        let mut values = crate::expr::merge::merge_same_types(&Any::Dynamic(d));
        if let Any::Dynamic(d) = values {
            values = Union::from_dynamic(sctx, d).into();
        }
        let m = Map::new(
            sctx.lookup_type_map(&Type::STRING, &values.typ()),
            offsets,
            keys.into(),
            values,
        );
        self.to_map(&m.into(), to)
    }

    /// Go's `mapToRecord`: casts `m`, a map with string keys, to the record
    /// type `to`, where the value of each field of `to` is the value of
    /// the map entry whose key is the field's name cast to the field's
    /// type.  As when casting a record to a record, an entry whose key
    /// isn't a field of `to` is omitted (or, with the strict option, makes
    /// the map an error) and a field with no entry is absent (see
    /// [`ComplexCaster::absent_field`]).  If a key appears more than once,
    /// its first entry is used.
    fn map_to_record(&self, vec: &Any, m: &Map, to: &Type) -> Any {
        let n = m.len();
        let to_fields = record_fields(to);
        let which: HashMap<&[u8], usize> = to_fields
            .iter()
            .enumerate()
            .map(|(k, f)| (f.name.as_bytes(), k))
            .collect();
        // The key type may be a named string type (or none, for an empty
        // map, which has no keys).
        let keys = vunder(&m.keys).clone();
        let mut kb = Builder::new();
        let mut key_at = |i: u32| -> Vec<u8> { value_at(&mut kb, &keys, i).1.to_vec() };
        if self.opts.strict
            && let Some(out) = self.strict_map_to_record(vec, m, &mut key_at, &which, to)
        {
            return out;
        }
        // For each field, index is the positions in m.values of its
        // entries and absent is the rows with no entry for it.
        let mut index: Vec<Vec<u32>> = vec![Vec::new(); to_fields.len()];
        let mut absent: Vec<Vec<u32>> = vec![Vec::new(); to_fields.len()];
        let mut found = vec![false; to_fields.len()];
        for row in 0..n {
            found.iter_mut().for_each(|f| *f = false);
            for i in m.offsets[row as usize]..m.offsets[row as usize + 1] {
                let Some(&k) = which.get(key_at(i).as_slice()) else {
                    // Skip a key that isn't a field.
                    continue;
                };
                if found[k] {
                    // Skip a duplicate.
                    continue;
                }
                index[k].push(i);
                found[k] = true;
            }
            for (k, found) in found.iter().enumerate() {
                if !found {
                    absent[k].push(row);
                }
            }
        }
        if to_fields.is_empty() {
            return Record::new(to.clone(), Vec::new(), n).into();
        }
        let mut fields = Vec::with_capacity(to_fields.len());
        for (k, f) in to_fields.iter().enumerate() {
            let field = if absent[k].len() == n as usize {
                self.absent_field(f, n)
            } else if absent[k].is_empty() {
                self.cast(&pick(&m.values, &index[k]), &f.ty)
            } else {
                let present = self.cast(&pick(&m.values, &index[k]), &f.ty);
                combine(
                    &present,
                    &absent[k],
                    self.absent_field(f, absent[k].len() as u32),
                )
            };
            fields.push(field);
        }
        self.build_record(to, fields)
    }

    /// Go's `strictMapToRecord`: handles the strict option for
    /// map_to_record.  Each map in `m` with a key that isn't a field of
    /// `to` is an error, as with a record with a field that isn't in `to`,
    /// and the other maps are cast to `to`.  If no map has such a key, it
    /// returns `None`.
    fn strict_map_to_record(
        &self,
        vec: &Any,
        m: &Map,
        key_at: &mut dyn FnMut(u32) -> Vec<u8>,
        which: &HashMap<&[u8], usize>,
        to: &Type,
    ) -> Option<Any> {
        let sctx = self.sctx();
        let n = m.len();
        let mut good = Vec::new();
        // tags is 0 for a map that is cast and otherwise 1 plus the index
        // in msgs of its error message.
        let mut tags = vec![0u32; n as usize];
        let mut msgs: Vec<String> = Vec::new();
        let mut rows: HashMap<String, Vec<u32>> = HashMap::new();
        for row in 0..n {
            let mut bad = None;
            for i in m.offsets[row as usize]..m.offsets[row as usize + 1] {
                let key = key_at(i);
                if !which.contains_key(key.as_slice()) {
                    bad = Some(key);
                    break;
                }
            }
            let Some(bad) = bad else {
                good.push(row);
                continue;
            };
            let msg = format!(
                "cannot cast to {}: no field {} in type",
                superdb::sup::format_type(to),
                superdb::sup::quoted_name(&String::from_utf8_lossy(&bad))
            );
            if !rows.contains_key(&msg) {
                msgs.push(msg.clone());
            }
            let k = msgs.iter().position(|m| *m == msg).unwrap();
            rows.entry(msg).or_default().push(row);
            tags[row as usize] = k as u32 + 1;
        }
        if msgs.is_empty() {
            return None;
        }
        let mut vals = Vec::with_capacity(msgs.len() + 1);
        if !good.is_empty() {
            // These maps have no such keys so they're cast normally (and
            // nested values are still cast strictly).
            vals.push(self.cast(&pick(vec, &good), to));
        } else {
            // The values of a dynamic must be non-nil.
            vals.push(Empty::new(to.clone()).into());
        }
        for msg in &msgs {
            vals.push(ErrorVec::new_wrapped(sctx, msg, &pick(vec, &rows[msg])).into());
        }
        Some(Dynamic::new(tags, vals).into())
    }
}

/// How well a value fits a member of a union that its cast to the member
/// succeeds for, best first.  A value that fits several members goes in one
/// of its own kind, which any fit before `Other` is.  Integers and floats
/// are each other's second choice.  Durations and times are kinds of their
/// own, not numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Fit {
    /// The value's own type.
    Same,
    /// The value's own type but for its name.
    SameUnder,
    /// The value's own kind (for a float, a float that is equal to it).
    Own,
    /// A float for a float, with a loss of precision.
    OwnInexact,
    /// A float for an integer or an integer for a float, equal to it.
    Near,
    /// A float for an integer, with a loss of precision.
    NearInexact,
    /// Another kind, an integer for a float that isn't equal to it, or an
    /// infinity for a finite number, which is out of the member's range.
    Other,
    /// The cast fails.
    No,
}

impl Fit {
    /// The fit of value `i` of `vec`, whose cast to the member is value `i`
    /// of `cast`.  If either is a union or an option, the fit is that of the
    /// value inside, except that a cast that takes a value out of its option
    /// is of another kind (e.g., some("5") cast to string is its text,
    /// `some("5")`).  `possible` is the bound on it from
    /// [`Fit::best_possible`].
    fn of(vec: &Any, cast: &Any, i: u32, possible: Fit) -> Fit {
        let (from_named, from, from_slot, from_options) = leaf(vec, i);
        let (to_named, to, to_slot, to_options) = leaf(cast, i);
        if from_options > to_options {
            return Fit::Other;
        }
        if possible == Fit::Same && from.typ() == to.typ() {
            return if from_named.map(Any::typ) == to_named.map(Any::typ) {
                Fit::Same
            } else {
                Fit::SameUnder
            };
        }
        match (Num::at(from, from_slot), Num::at(to, to_slot)) {
            (Some(Num::F(from)), Some(Num::F(to))) => {
                if from == to || from.is_nan() {
                    Fit::Own
                } else if to.is_infinite() {
                    Fit::Other
                } else {
                    Fit::OwnInexact
                }
            }
            (Some(Num::F(from)), Some(to)) => {
                if from.fract() == 0.0 && from as i128 == to.to_i128() {
                    Fit::Near
                } else {
                    Fit::Other
                }
            }
            (Some(from), Some(Num::F(to))) => {
                if to.is_infinite() {
                    Fit::Other
                } else if from.to_i128() == to as i128 {
                    Fit::Near
                } else {
                    Fit::NearInexact
                }
            }
            (Some(_), Some(_)) => Fit::Own,
            (None, None) if same_kind(&from.typ(), &to.typ()) => Fit::Own,
            _ => Fit::Other,
        }
    }

    /// A bound on the fit of values of type `from` to `member`: none fits
    /// better.  [`Fit::of`] isn't called where this is `Other`, so it must
    /// be right for every type, if only by giving `Same`.
    fn best_possible(from: &Type, member: &Type, depth: usize) -> Fit {
        let (from, member) = (from.under(), member.under());
        if matches!(from, Type::Option(_) | Type::Union(_)) {
            // It depends on the value inside, which may be a none.
            return Fit::Same;
        }
        match view(member) {
            // Deeper types aren't worth following to skip a cast.
            _ if depth > 3 => Fit::Same,
            TypeView::Union(types) => types
                .iter()
                .map(|t| Fit::best_possible(from, t, depth + 1))
                .min()
                .unwrap_or(Fit::Same),
            TypeView::Option(inner) => Fit::best_possible(from, inner, depth + 1),
            _ => {
                let (f, m) = (from.id(), member.id());
                if from == member {
                    Fit::Same
                } else if is_integer(f) && is_integer(m) || is_float(f) && is_float(m) {
                    Fit::Own
                } else if is_integer(f) && is_float(m) || is_float(f) && is_integer(m) {
                    Fit::Near
                } else if same_kind(from, member) {
                    Fit::Own
                } else {
                    Fit::Other
                }
            }
        }
    }
}

/// Whether two underlying types, neither a number, are of the same kind: the
/// same primitive type, or both records, both arrays and so on.
fn same_kind(a: &Type, b: &Type) -> bool {
    a.kind() == b.kind() && (a.kind() != superdb::Kind::Primitive || a == b)
}

/// The vector and slot of the value at `slot` of `vec` with any names,
/// unions and options removed, the vector of its named type if it has one,
/// and the number of options.
fn leaf(mut vec: &Any, mut slot: u32) -> (Option<&Any>, &Any, u32, usize) {
    let mut options = 0;
    let mut named = None;
    loop {
        let d = match vec {
            Any::Dynamic(d) => d,
            Any::Union(u) => {
                named = None;
                u.dynamic()
            }
            _ => {
                (vec, slot) = match vec {
                    Any::Named(v) => {
                        named = named.or(Some(vec));
                        (&v.any, slot)
                    }
                    Any::Option(v) => {
                        named = None;
                        options += 1;
                        (&v.any, slot)
                    }
                    Any::Const(v) => (&v.any, 0),
                    Any::Dict(v) => (&v.any, u32::from(v.index[slot as usize])),
                    Any::View(v) => (&v.any, v.index[slot as usize]),
                    _ => return (named, vec, slot, options),
                };
                continue;
            }
        };
        vec = &d.values[d.tags[slot as usize] as usize];
        slot = d.forward_tag_map()[slot as usize];
    }
}

/// A group of lists whose elements have the same set of piece types (Go's
/// `listGroup` and `mapGroup`).
struct ListGroup {
    index: Vec<u32>,
    offsets: Vec<u32>,
}

/// Go's `constOf`: a vector of `n` copies of the single value in `vec`.
/// Since only primitive values may be constants, unions, options, named
/// types, errors, and the unit types are returned as themselves over a
/// constant, super(all) values are copied, and other complex values are
/// repeated with a view.
fn const_of(sctx: &superdb::Context, vec: &Any, n: u32) -> Any {
    stack::grow(|| match vec {
        Any::Dynamic(d) => const_of(sctx, &d.values[d.tags[0] as usize], n),
        Any::Union(u) => {
            let tag = u.tags()[0];
            let tags = vec![tag; n as usize];
            let mut vals = u.values().to_vec();
            vals[tag as usize] = const_of(sctx, &vals[tag as usize], n);
            Union::new(u.typ.clone(), tags, vals).into()
        }
        Any::Option(o) => {
            if let Any::None(_) = o.any {
                return OptionVec::new_none(o.typ.clone(), n).into();
            }
            OptionVec::new_some(o.typ.clone(), const_of(sctx, &o.any, n)).into()
        }
        Any::Named(nv) => Named::new(nv.typ.clone(), const_of(sctx, &nv.any, n)).into(),
        Any::Error(e) => ErrorVec::new(e.typ.clone(), const_of(sctx, &e.vals, n)).into(),
        Any::Super(s) if matches!(s.values, Any::Bytes(_)) => {
            let Any::Bytes(values) = &s.values else {
                unreachable!()
            };
            let bytes = values.value(0);
            let ids = s.subtypes.raw_ids();
            let mut b = new_value_builder(&Type::ALL);
            for _ in 0..n {
                b.write(bytes);
            }
            Super {
                typ: s.typ.clone(),
                values: b.build(sctx),
                subtypes: Arc::new(s.subtypes.with_type_ids(vec![ids[0]; n as usize])),
            }
            .into()
        }
        Any::None(_) => NoneVec::new(n).into(),
        Any::Null(_) => Null::new(n).into(),
        Any::Missing(_) => Missing::new(n).into(),
        _ => {
            if vec.typ().id() < superdb::FIRST_COMPLEX_ID {
                if matches!(vec, Any::View(_) | Any::Const(_) | Any::Dict(_)) {
                    // A constant's value must be flat, but a value picked
                    // from a union, say, is in a view.
                    let mut b = Builder::new();
                    let (typ, body) = value_at(&mut b, vec, 0);
                    return Const::from_value(sctx, &typ, body, n).into();
                }
                return Const::new(vec.clone(), n).into();
            }
            // Only primitive values may be constants so a complex value is
            // repeated with a view.
            pick(vec, &vec![0; n as usize])
        }
    })
}

/// Go's `newList`: an array or set vector.  Casting the elements may
/// change their order or make them equal, so a set's elements are
/// normalized.
fn new_list(typ: &Type, offsets: Vec<u32>, vals: Any) -> Any {
    if let Type::Set(_) = typ {
        return normalize_set(typ.clone(), offsets, vals).into();
    }
    Array::new(typ.clone(), offsets, vals).into()
}

/// Whether casting the string `b` to a timestamp isn't ported.
fn unported_time(b: &[u8]) -> bool {
    super::dateparse::parse_any(b) == super::dateparse::Parsed::Unsupported
}

/// Go's `retype`: `vec` as a vector of `typ`, which has the same
/// underlying type.
fn retype(vec: &Any, typ: &Type) -> Any {
    if vec.typ() == *typ {
        return vec.clone();
    }
    let vec = vunder(vec);
    match typ {
        Type::Named(n) => Named::new(typ.clone(), retype(vec, n.inner())).into(),
        // A ref vector is a named vector of the ref type.
        Type::Ref(r) => Named::new(typ.clone(), retype(vec, &r.1)).into(),
        _ => vec.clone(),
    }
}

/// Go's `under`: the underlying vector of `vec` with any named types and
/// views removed.
fn under(vec: &Any) -> Any {
    vunder(&push_view_or_const(vunder(vec))).clone()
}

/// Returns true if `vec`'s values are of a type whose underlying type is
/// missing.  (A dynamic's values aren't of one type.)
fn is_missing(vec: &Any) -> bool {
    !matches!(vec, Any::Dynamic(_)) && *vec.typ().under() == Type::MISSING
}

/// Go's `unionHas`.
fn union_has(typ: &Type, member: &Type) -> bool {
    match view(typ.under()) {
        TypeView::Union(types) => types.contains(member),
        _ => false,
    }
}

/// Go's `singletonUnionNullish`: T if `types` are T and missing or null.
fn singleton_union_nullish(types: &[Type]) -> Option<&Type> {
    if types.len() == 2 {
        let nullish = |t: &Type| *t == Type::MISSING || *t == Type::NULL;
        if nullish(&types[0]) {
            return Some(&types[1]);
        }
        if nullish(&types[1]) {
            return Some(&types[0]);
        }
    }
    None
}

/// The deepest nesting of union types the union matching follows, which
/// only a recursive type reaches.  (Go's recursion doesn't stop.)
const MAX_UNION_DEPTH: usize = 1000;

/// Go's `nestedUnionTag`: the tag of the first member of a union of
/// `types` whose underlying type is a union that `in` is a member of (or
/// compatible with), recursively, or `None` if there is none.
fn nested_union_tag(input: &Type, types: &[Type], depth: usize) -> Option<usize> {
    if depth > MAX_UNION_DEPTH {
        return None;
    }
    stack::grow(|| {
        types.iter().position(|member| {
            let TypeView::Union(inner) = view(member.under()) else {
                return false;
            };
            best_union_tag(input, member).is_some()
                || nested_union_tag(input, inner, depth + 1).is_some()
        })
    })
}

/// Go's `bestUnionTag`: the most specific union tag for `input` within
/// `out`.  See the sam caster.
fn best_union_tag(input: &Type, out: &Type) -> Option<usize> {
    let TypeView::Union(types) = view(out.under()) else {
        return None;
    };
    let type_under_in = input.under();
    let mut underlying = None;
    let mut compatible = None;
    for (i, t) in types.iter().enumerate() {
        if t == input {
            return Some(i);
        }
        if t == type_under_in && underlying.is_none() {
            underlying = Some(i);
        }
        if t.under() == type_under_in && compatible.is_none() {
            compatible = Some(i);
        }
    }
    underlying.or(compatible)
}

/// Go's `HasError`: true if `typ` is or contains an error type, which for
/// a cast result means the cast failed in whole or in part.  (Go recurses
/// forever on a recursive type; a named type is looked into once here.)
pub fn has_error(typ: &Type) -> bool {
    fn walk(typ: &Type, seen: &mut Vec<u32>) -> bool {
        if let Type::Named(_) = typ {
            let id = typ.type_id();
            if seen.contains(&id) {
                return false;
            }
            seen.push(id);
        }
        stack::grow(|| match view(typ.under()) {
            TypeView::Error(_) => true,
            TypeView::Record(fields) => fields.iter().any(|f| walk(&f.ty, seen)),
            TypeView::Array(t) | TypeView::Set(t) | TypeView::Option(t) => walk(t, seen),
            TypeView::Map(k, v) => walk(k, seen) || walk(v, seen),
            TypeView::Union(types) => types.iter().any(|t| walk(t, seen)),
            _ => false,
        })
    }
    walk(typ, &mut Vec::new())
}

/// True if `typ`'s underlying type is super(all), the type of any.
fn is_super_all(typ: &Type) -> bool {
    matches!(view(typ.under()), TypeView::Super(inner) if *inner == Type::ALL)
}

/// Go's `AdmitsNull`: true if `typ` is null or a union with a null
/// member.
pub fn admits_null(typ: &Type) -> bool {
    fn walk(typ: &Type, depth: usize) -> bool {
        match view(typ.under()) {
            TypeView::Union(types) if depth < MAX_UNION_DEPTH => {
                stack::grow(|| types.iter().any(|t| walk(t, depth + 1)))
            }
            _ => *typ.under() == Type::NULL,
        }
    }
    walk(typ, 0)
}

/// Go's `isStringKeyType`: true if `typ` is string or none, the key type
/// of an empty map literal.
fn is_string_key_type(typ: &Type) -> bool {
    let typ = typ.under();
    *typ == Type::STRING || *typ == Type::NONE
}

fn record_fields(typ: &Type) -> &[Field] {
    match view(typ) {
        TypeView::Record(fields) => fields,
        _ => unreachable!("not a record type: {typ}"),
    }
}

fn map_types(typ: &Type) -> (&Type, &Type) {
    match view(typ) {
        TypeView::Map(k, v) => (k, v),
        _ => unreachable!("not a map type: {typ}"),
    }
}

fn union_members(typ: &Type) -> &[Type] {
    match view(typ) {
        TypeView::Union(types) => types,
        _ => unreachable!("not a union type: {typ}"),
    }
}

/// Go's `elems`: the cast elements of a set of containers (or the keys or
/// values of a set of maps) so that the containers can be rebuilt with
/// the element type of each container determined by the types of its
/// elements.
struct Elems {
    pieces: Vec<Any>,
    /// The piece of each element and its index in the piece, or `None` if
    /// there's a single piece.
    tags: Option<(Vec<u32>, Vec<u32>)>,
}

impl Elems {
    /// Go's `newElems`.
    fn new(vec: Any) -> Elems {
        match &vec {
            Any::Dynamic(d) => Elems {
                pieces: d.values.clone(),
                tags: Some((d.tags.clone(), d.forward_tag_map().to_vec())),
            },
            _ => Elems {
                pieces: vec![vec],
                tags: None,
            },
        }
    }

    fn tag(&self, i: u32) -> u32 {
        match &self.tags {
            Some((tags, _)) => tags[i as usize],
            None => 0,
        }
    }

    fn local_index(&self, i: u32) -> u32 {
        match &self.tags {
            Some((_, local)) => local[i as usize],
            None => i,
        }
    }

    /// Go's `key`: a string identifying the set of piece types of elements
    /// `lo` through `hi - 1`.
    fn key(&self, lo: u32, hi: u32) -> String {
        if lo == hi {
            return "empty".into();
        }
        let Some((tags, _)) = &self.tags else {
            return "0".into();
        };
        let mut set: Vec<u32> = Vec::new();
        for &t in &tags[lo as usize..hi as usize] {
            if !set.contains(&t) {
                set.push(t);
            }
        }
        set.sort();
        let mut s = String::new();
        for t in set {
            s.push_str(&t.to_string());
            s.push(',');
        }
        s
    }

    /// Go's `build`: the element type and element vector for the elements
    /// in `index` (which all have the same set of piece types).  As with
    /// the sam caster, the element type is the type of the elements if
    /// they have a single type and otherwise the union of the (flattened)
    /// types.
    fn build(&self, sctx: &superdb::Context, index: &[u32]) -> (Type, Any) {
        let mut piece_tags: Vec<u32> = Vec::new();
        for &i in index {
            let t = self.tag(i);
            if !piece_tags.contains(&t) {
                piece_tags.push(t);
            }
        }
        let types: Vec<Type> = piece_tags
            .iter()
            .map(|&t| self.pieces[t as usize].typ())
            .collect();
        let flat = flatten(&types);
        if flat.len() == 1 && types.len() == 1 && types[0] == flat[0] {
            // The elements all come from one piece.
            let local: Vec<u32> = index.iter().map(|&i| self.local_index(i)).collect();
            return (
                flat[0].clone(),
                pick(&self.pieces[piece_tags[0] as usize], &local),
            );
        }
        if flat.len() == 1 {
            // The elements come from several pieces of the same type.
            let sources: Vec<(&Any, u32)> = index
                .iter()
                .map(|&i| (&self.pieces[self.tag(i) as usize], self.local_index(i)))
                .collect();
            return (flat[0].clone(), concat(sctx, &flat[0], &sources));
        }
        let union = sctx.must_lookup_type_union(&flat);
        let union_types = union_members(&union);
        // Each element becomes a value of the union, whose type is the
        // element's own type with any union removed.
        let mut members: Vec<Vec<(&Any, u32)>> = vec![Vec::new(); union_types.len()];
        let mut tags = Vec::with_capacity(index.len());
        for &i in index {
            let (vec, slot) = member(&self.pieces[self.tag(i) as usize], self.local_index(i));
            let tag = union
                .union_tag(&vec.typ())
                .expect("a flattened type is a member of the union");
            tags.push(tag as u32);
            members[tag].push((vec, slot));
        }
        let vals = members
            .iter()
            .enumerate()
            .map(|(tag, srcs)| concat(sctx, &union_types[tag], srcs))
            .collect();
        (union.clone(), Union::new(union, tags, vals).into())
    }
}

/// Go's `elems.member`: the vector and slot of the value at `slot` of
/// `vec` with any unions removed (as with Go's `super.Flatten`, named
/// unions are not removed).
fn member(mut vec: &Any, mut slot: u32) -> (&Any, u32) {
    while let Any::Union(u) = vec {
        let d = u.dynamic();
        let tag = d.tags[slot as usize];
        slot = d.forward_tag_map()[slot as usize];
        vec = &u.values()[tag as usize];
    }
    (vec, slot)
}

/// Go's `elems.concat`: a vector of `typ` with the values from `sources`
/// in the order given, using a pick when there's a single source.
fn concat(sctx: &superdb::Context, typ: &Type, sources: &[(&Any, u32)]) -> Any {
    if sources.is_empty() {
        return Empty::new(typ.clone()).into();
    }
    let first = sources[0].0;
    if sources.iter().all(|(v, _)| same_vector(v, first)) {
        let index: Vec<u32> = sources.iter().map(|&(_, slot)| slot).collect();
        return pick(first, &index);
    }
    let mut b = new_value_builder(typ);
    let mut sb = Builder::new();
    for &(v, slot) in sources {
        sb.truncate();
        v.serialize(&mut sb, slot);
        b.write(scode::body(sb.bytes()));
    }
    b.build(sctx)
}

/// Returns true if `a` and `b` are the same vector (Go's comparison of
/// interface values holding pointers).
fn same_vector(a: &Any, b: &Any) -> bool {
    macro_rules! same {
        ($($v:ident),*) => {
            match (a, b) {
                $((Any::$v(a), Any::$v(b)) => Arc::ptr_eq(a, b),)*
                _ => false,
            }
        };
    }
    same!(
        Int, Uint, Float, Bool, Bytes, String, Ip, Net, Uuid, TypeValue, Enum, Empty, TypeOnly,
        Record, Array, Set, Map, Union, Dynamic, Error, Named, Super, Option, Const, Dict, View
    )
}

/// Go's `super.Flatten`: the members of the unions in `types` (but not of
/// named unions) and the other types, deduplicated and in canonical
/// order.
fn flatten(types: &[Type]) -> Vec<Type> {
    fn add(out: &mut Vec<Type>, t: &Type) {
        match t {
            Type::Union(members) => members.iter().for_each(|m| add(out, m)),
            t => out.push(t.clone()),
        }
    }
    let mut out = Vec::new();
    for t in types {
        add(&mut out, t);
    }
    superdb::unique_types(out)
}

/// Go's `super.BestUnionMatch`: the tag of the member of a union of
/// `types` that a record, array, set or map type `input` best matches
/// structurally, or `None` if `input` isn't one or none matches.
fn best_union_match(input: &Type, types: &[Type]) -> Option<usize> {
    match view(input.under()) {
        TypeView::Record(_) | TypeView::Array(_) | TypeView::Set(_) | TypeView::Map(..) => {}
        _ => return None,
    }
    best_member(input, types, 0).map(|(tag, _)| tag)
}

/// The deepest recursion of [`match_type`], which only recursive types
/// reach.  (Go's recursion doesn't stop.)
const MAX_MATCH_DEPTH: usize = 2000;

/// Go's `bestMember`: the tag and score of the member of `types` that best
/// matches `input`.
fn best_member(input: &Type, types: &[Type], depth: usize) -> Option<(usize, i64)> {
    let is_record = matches!(view(input.under()), TypeView::Record(_));
    for maps in [false, true] {
        if maps && !is_record {
            break;
        }
        let mut best: Option<(usize, i64)> = None;
        for (tag, member) in types.iter().enumerate() {
            if is_record && is_map_type(member) != maps {
                continue;
            }
            if let Some(score) = match_type(input, member, depth + 1)
                && best.is_none_or(|(_, b)| score > b)
            {
                best = Some((tag, score));
            }
        }
        if best.is_some() {
            return best;
        }
    }
    None
}

fn is_map_type(typ: &Type) -> bool {
    let typ = match typ {
        Type::Option(inner) => inner,
        t => t,
    };
    matches!(view(typ.under()), TypeView::Map(..))
}

/// Go's `matchType`: whether `input` can be cast to `out` structurally
/// and, if so, a score counting the leaf types of `input` that match
/// `out` exactly.
fn match_type(input: &Type, out: &Type, depth: usize) -> Option<i64> {
    if depth > MAX_MATCH_DEPTH {
        return None;
    }
    stack::grow(|| match_type_here(input, out, depth))
}

fn match_type_here(input: &Type, out: &Type, depth: usize) -> Option<i64> {
    if input == out {
        return Some(count_leaves(input, 0));
    }
    match out {
        Type::Option(inner) => return match_type(input, inner, depth + 1),
        Type::Named(n) => return match_type(input, n.inner(), depth + 1),
        Type::Ref(r) => return match_type(input, &r.1, depth + 1),
        _ => {}
    }
    match input {
        Type::Named(n) => return match_type(n.inner(), out, depth + 1),
        Type::Ref(r) => return match_type(&r.1, out, depth + 1),
        Type::Option(inner) => return match_type(inner, out, depth + 1),
        Type::Union(types) => {
            // A union input matches if any of its members does.
            let mut best = None;
            for t in types.iter() {
                if let Some(score) = match_type(t, out, depth + 1)
                    && best.is_none_or(|b| score > b)
                {
                    best = Some(score);
                }
            }
            return best;
        }
        _ => {}
    }
    if let Type::Union(types) = out {
        return best_member(input, types, depth).map(|(_, score)| score);
    }
    if *input == Type::NULL || *input == Type::NONE {
        // Null and none can be cast to anything.
        return Some(0);
    }
    match input {
        Type::Record(in_fields) => {
            if let Type::Map(kv) = out {
                // A record matches a map with string keys whose value type
                // each field matches.
                if *kv.0.under() != Type::STRING {
                    return None;
                }
                let mut score = 0;
                for f in in_fields.iter() {
                    score += match_type(&f.ty, &kv.1, depth + 1)?;
                }
                return Some(score);
            }
            let Type::Record(out_fields) = out else {
                return None;
            };
            let mut score = 0;
            for f in in_fields.iter() {
                let of = out_fields.iter().find(|o| o.name == f.name)?;
                score += match_type(&f.ty, &of.ty, depth + 1)?;
            }
            for f in out_fields.iter() {
                if !in_fields.iter().any(|i| i.name == f.name) && !matches!(f.ty, Type::Option(_)) {
                    return None;
                }
            }
            Some(score)
        }
        Type::Array(inner) | Type::Set(inner) => match out {
            Type::Array(o) | Type::Set(o) => match_type(inner, o, depth + 1),
            _ => None,
        },
        Type::Map(in_kv) => {
            let Type::Map(out_kv) = out else {
                return None;
            };
            let k = match_type(&in_kv.0, &out_kv.0, depth + 1)?;
            let v = match_type(&in_kv.1, &out_kv.1, depth + 1)?;
            Some(k + v)
        }
        Type::Error(inner) => {
            let Type::Error(o) = out else {
                return None;
            };
            match_type(inner, o, depth + 1)
        }
        // input is a primitive type, which may be cast to another
        // primitive type (though the cast may fail for some values).
        _ => is_primitive_type(out).then_some(0),
    }
}

/// Go's `IsPrimitiveType`: not a container type (a record, array, set,
/// map or union).
fn is_primitive_type(typ: &Type) -> bool {
    !matches!(
        view(typ.under()),
        TypeView::Record(_)
            | TypeView::Array(_)
            | TypeView::Set(_)
            | TypeView::Map(..)
            | TypeView::Union(_)
    )
}

/// Go's `countLeaves`.
fn count_leaves(typ: &Type, depth: usize) -> i64 {
    if depth > MAX_MATCH_DEPTH {
        return 0;
    }
    stack::grow(|| match typ {
        Type::Named(n) => count_leaves(n.inner(), depth + 1),
        Type::Ref(r) => count_leaves(&r.1, depth + 1),
        Type::Option(t) | Type::Array(t) | Type::Set(t) | Type::Error(t) => {
            count_leaves(t, depth + 1)
        }
        Type::Record(fields) => fields.iter().map(|f| count_leaves(&f.ty, depth + 1)).sum(),
        Type::Map(kv) => count_leaves(&kv.0, depth + 1) + count_leaves(&kv.1, depth + 1),
        Type::Union(types) => types
            .iter()
            .map(|t| count_leaves(t, depth + 1))
            .max()
            .unwrap_or(0),
        _ => 1,
    })
}

/// Whether `typ` is a record, array, set or map type.
fn is_container(typ: &Type) -> bool {
    matches!(
        typ,
        Type::Record(_) | Type::Array(_) | Type::Set(_) | Type::Map(_)
    )
}
