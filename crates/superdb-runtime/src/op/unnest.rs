//! The unnest operator (Go's `runtime/op/unnest.go`).
//!
//! `unnest e` outputs the elements of each array or set that `e` gives.
//! `unnest {f, arr}`, where the compiler sets `field` to the name of the
//! last field (`arr`), outputs a copy of the record for each element of
//! `arr` with `arr` replaced by that element.  `unnest e into (query)` is
//! compiled to an unnest whose expression is a subquery (see
//! [`super::subquery`]), so it needs nothing special here.

use std::sync::Arc;

use superdb_vector::types::{Type, TypeView, record_fields, type_under, view};
use superdb_vector::{
    APPLY_NONE, APPLY_RIP_UNIONS, Any, Dynamic, Error as ErrorVec, Kind, Record, apply, deunion,
    pick, push_view_or_const, stitch_vec, under,
};

use super::nones::{drop_plain_nones, drop_plain_nones_from, is_none_vec};
use super::vsubquery::{Mapped, compose};
use crate::context::Context;
use crate::error::Result;
use crate::expr::{BoxEval, Evaluator, SuperDefuse};
use crate::vio::{BoxPuller, Puller};

/// The unnest operator (Go's `Unnest`).  If `field` isn't empty, the
/// unnested value is a record whose field named `field` is unnested and
/// whose other fields are copied to each unnested value.  Otherwise, the
/// unnested value must be an array or set.
pub struct Unnest {
    parent: BoxPuller,
    unnester: Unnester,
}

/// What an [`Unnest`] does to each vector, apart from pulling it.
pub(crate) struct Unnester {
    rctx: Arc<Context>,
    defuse: SuperDefuse,
    expr: BoxEval,
    field: String,
}

/// The unnested values of a vector and, for each slot of the vector, the
/// range of the unnested values that came from it (Go's pair of
/// `vector.Any` and `[]uint32` results of `flatten`).
///
/// Go returns a nil vector for slots that produce nothing (nulls and plain
/// nones) and nil offsets when the values map one-to-one to the input's
/// slots (errors for values that aren't arrays).
///
/// `errs` isn't in Go.  It marks the values that are errors for whole
/// slots (values that aren't arrays) among the elements of slots that are
/// arrays, so [`Unnester::flatten_record`] can tell an error element of an
/// array, which it puts in a record, from an error for a non-array value,
/// which it outputs as it is.  Go can't tell them apart, so whether it
/// puts the error for a non-array value in a record depends on the other
/// values in its batch (see port/DIVERGENCES.md).
struct Flat {
    /// The unnested values, or `None` if there are none.
    vals: Option<Any>,
    /// `offsets[k]..offsets[k+1]` are the values of slot `k`, or `None` if
    /// slot `k` gave exactly value `k` (an error).
    offsets: Option<Vec<u32>>,
    /// The positions in `vals`, in order, of errors for non-array values,
    /// when `offsets` isn't `None`.
    errs: Vec<u32>,
}

impl Flat {
    const NOTHING: Flat = Flat {
        vals: None,
        offsets: None,
        errs: Vec::new(),
    };

    fn one_to_one(vals: Any) -> Flat {
        Flat {
            vals: Some(vals),
            offsets: None,
            errs: Vec::new(),
        }
    }

    fn one_to_one_or_nothing(vals: Option<Any>) -> Flat {
        match vals {
            Some(vals) => Flat::one_to_one(vals),
            None => Flat::NOTHING,
        }
    }

    fn elements(vals: Any, offsets: Vec<u32>) -> Flat {
        Flat {
            vals: Some(vals),
            offsets: Some(offsets),
            errs: Vec::new(),
        }
    }
}

impl Unnest {
    /// Go's `NewUnnest`.
    pub fn new(rctx: &Arc<Context>, parent: BoxPuller, expr: BoxEval, field: &str) -> Unnest {
        Unnest {
            parent,
            unnester: Unnester::new(rctx, expr, field),
        }
    }
}

impl Unnester {
    pub(crate) fn new(rctx: &Arc<Context>, expr: BoxEval, field: &str) -> Unnester {
        Unnester {
            rctx: rctx.clone(),
            defuse: SuperDefuse::new(rctx),
            expr,
            field: field.to_string(),
        }
    }

    /// The value to unnest for each value of `this`.
    pub(super) fn eval(&mut self, this: &Any) -> Any {
        // Deeply deunion but don't defuse: a super value is defused
        // only as needed by flatten so the elements of a fused array
        // stay fused.
        rip_unions(&self.expr.eval(this))
    }

    /// The number of values each value of `vec`, from [`Unnester::eval`],
    /// unnests to, without unnesting it.  It's an estimate only for values
    /// that `flatten` must defuse first.
    pub(super) fn lengths(&self, vec: &Any) -> Vec<usize> {
        let field = (!self.field.is_empty()).then_some(self.field.as_str());
        (0..vec.len())
            .map(|slot| unnested_len(vec, slot, field) as usize)
            .collect()
    }

    /// The unnested values of `vec`, from [`Unnester::eval`], and the slots
    /// of `vec` they came from (Go's `Unnest.Map`), or `None` if there are
    /// none.  The slots are left out unless `slots`.
    pub(super) fn map(&mut self, vec: &Any, slots: bool) -> Option<Mapped> {
        let flat = self.flatten(vec, !self.field.is_empty());
        if !slots {
            let vec = drop_plain_nones(flat.vals?)?;
            return Some(Mapped { vec, from: None });
        }
        let from = flat.offsets.map(|offsets| {
            let mut from = Vec::with_capacity(offsets.last().map_or(0, |&n| n as usize));
            for (slot, w) in offsets.windows(2).enumerate() {
                from.extend(std::iter::repeat_n(slot as u32, (w[1] - w[0]) as usize));
            }
            debug_assert_eq!(flat.vals.as_ref().map_or(0, Any::len), from.len() as u32);
            from
        });
        let out = drop_plain_nones_from(flat.vals?)?;
        Some(Mapped {
            vec: out.vec,
            from: compose(from, out.from),
        })
    }

    /// Go's `flatten`: unnests `vec`, which is a record whose field named
    /// `self.field` is unnested if `record` is true and otherwise an array
    /// or set.
    fn flatten(&mut self, vec: &Any, record: bool) -> Flat {
        // Arrays nest as deeply as the parser allows, and so do the
        // unions and super values flatten recurses through.
        superdb_vector::stack::grow(|| self.flatten_of(vec, record))
    }

    fn flatten_of(&mut self, vec: &Any, record: bool) -> Flat {
        if let Any::Dynamic(d) = vec {
            return self.flatten_dynamic(d, record);
        }
        if vec.is_empty() || is_none_vec(vec) {
            // An empty vector (e.g., a member of a union with no values)
            // has nothing to unnest.
            return Flat::NOTHING;
        }
        if vec.kind() == Kind::Super {
            return self.flatten_super(vec, record);
        }
        let mut vec = under(vec).clone();
        if let Any::Const(c) = &vec {
            // Expand a constant (e.g., under(<int64|string>)) so it can be
            // unnested like any other vector.
            let index = vec![0u32; vec.len() as usize];
            vec = under(&pick(&c.any, &index)).clone();
        }
        match vec.kind() {
            Kind::Null => return Flat::NOTHING,
            Kind::Record if record => {
                if let Any::Record(rec) = push_view_or_const(&vec) {
                    return self.flatten_record(&rec);
                }
            }
            Kind::Array => {
                if let Any::Array(a) = push_view_or_const(&vec) {
                    return Flat::elements(deunion(&a.values), a.offsets.clone());
                }
            }
            Kind::Set => {
                if let Any::Set(s) = push_view_or_const(&vec) {
                    return Flat::elements(deunion(&s.values), s.offsets.clone());
                }
            }
            _ => {}
        }
        Flat::one_to_one(
            ErrorVec::new_wrapped(&self.rctx.sctx, "unnest: encountered non-array value", &vec)
                .into(),
        )
    }

    /// Go's `flattenSuper`: unnests a super value.  The elements of a fused
    /// array or set are themselves self-describing (i.e., each is a value
    /// of the element's fused type that is either a super value or of a
    /// type that needs no subtype to defuse), so the unnested elements are
    /// simply the fused elements, which are defused later only if and when
    /// needed.  Any other super value (e.g., a fused record, whose subtypes
    /// may lack some of its fields, or `super(all)`) is defused.
    fn flatten_super(&mut self, vec: &Any, record: bool) -> Flat {
        let vec = push_view_or_const(vec);
        if let Any::Super(sup) = &vec
            && !record
            && is_fused_list(&sup.typ)
        {
            return self.flatten(&rip_unions(&sup.values), false);
        }
        let defused = self.defuse.eval(&vec);
        self.flatten(&rip_unions(&defused), record)
    }

    /// Go's `flattenDynamic`.
    fn flatten_dynamic(&mut self, vec: &Dynamic, record: bool) -> Flat {
        let flats: Vec<Flat> = vec.values.iter().map(|v| self.flatten(v, record)).collect();
        // Rebuild the tag map.  Go keeps a nil vector in the Dynamic for
        // each tag that produced nothing; a Rust Dynamic can't hold one,
        // so those tags are dropped and the others renumbered.
        let mut renumber = vec![u32::MAX; flats.len()];
        let mut vecs = Vec::new();
        for (tag, flat) in flats.iter().enumerate() {
            if let Some(vals) = &flat.vals {
                renumber[tag] = vecs.len() as u32;
                vecs.push(vals.clone());
            }
        }
        // For each tag, a mark for each of its values that is an error
        // for a non-array value.
        let err_marks: Vec<Option<Vec<bool>>> = flats
            .iter()
            .map(|flat| match &flat.vals {
                Some(vals) if !flat.errs.is_empty() => {
                    let mut marks = vec![false; vals.len() as usize];
                    for &e in &flat.errs {
                        marks[e as usize] = true;
                    }
                    Some(marks)
                }
                _ => None,
            })
            .collect();
        let mut counts = vec![0u32; flats.len()];
        let mut offsets = Vec::with_capacity(vec.tags.len() + 1);
        offsets.push(0u32);
        let mut tags = Vec::new();
        let mut errs = Vec::new();
        for &tag in &vec.tags {
            let flat = &flats[tag as usize];
            if flat.vals.is_some() {
                let new_tag = renumber[tag as usize];
                match &flat.offsets {
                    Some(offs) => {
                        let start = counts[tag as usize] as usize;
                        let (lo, hi) = (offs[start], offs[start + 1]);
                        if let Some(marks) = &err_marks[tag as usize] {
                            for k in lo..hi {
                                if marks[k as usize] {
                                    errs.push(tags.len() as u32 + k - lo);
                                }
                            }
                        }
                        tags.extend(std::iter::repeat_n(new_tag, (hi - lo) as usize));
                        counts[tag as usize] += 1;
                    }
                    None => {
                        // An error for a non-array value.
                        errs.push(tags.len() as u32);
                        tags.push(new_tag);
                    }
                }
            }
            // A null or plain none produces no values.
            offsets.push(tags.len() as u32);
        }
        if tags.is_empty() {
            // Every slot is a null or plain none, which produce no values.
            return Flat::NOTHING;
        }
        Flat {
            vals: Some(stitch_vec(&Dynamic::new(tags, vecs).into())),
            offsets: Some(offsets),
            errs,
        }
    }

    /// Go's `flattenRecord`: unnests the field named `self.field` of each
    /// record in `vec` and copies the record's other fields to each
    /// unnested value.
    fn flatten_record(&mut self, vec: &Record) -> Flat {
        let Some(k) = record_fields(&vec.typ)
            .iter()
            .position(|f| f.name == self.field)
        else {
            // The field is absent since its value is a plain none, which
            // disappears from a record, so as for an unnamed unnest,
            // there's nothing to unnest.
            return Flat::NOTHING;
        };
        if let Any::Union(union) = &vec.fields[k] {
            // Split the records by the type of the field and unnest each
            // part as a member of a Dynamic.
            let dynamic = union.dynamic().clone();
            let rtags = dynamic.reverse_tag_map();
            let vals = dynamic
                .values
                .iter()
                .enumerate()
                .map(|(i, val)| {
                    let fields = vec
                        .fields
                        .iter()
                        .enumerate()
                        .map(|(j, f)| {
                            if j == k {
                                val.clone()
                            } else {
                                pick(f, &rtags[i])
                            }
                        })
                        .collect();
                    self.new_record(&vec.typ, fields)
                })
                .collect();
            return self.flatten_dynamic(&Dynamic::new(dynamic.tags.clone(), vals), true);
        }
        let flat = self.flatten(&vec.fields[k], false);
        let (Some(vals), Some(offsets)) = (&flat.vals, &flat.offsets) else {
            // vals is None for nulls or errors for non-array values.
            return Flat::one_to_one_or_nothing(flat.vals);
        };
        // The slot of each unnested value.
        let mut index = Vec::with_capacity(vals.len() as usize);
        for slot in 0..vec.len() {
            let n = offsets[slot as usize + 1] - offsets[slot as usize];
            index.extend(std::iter::repeat_n(slot, n as usize));
        }
        if flat.errs.is_empty() {
            let out = self.records_of(vec, k, vals.clone(), &index);
            return Flat {
                vals: Some(out),
                offsets: flat.offsets,
                errs: Vec::new(),
            };
        }
        // Errors for non-array values are output as they are, not in
        // records, so split the values into elements, which go in
        // records, and those errors, and stitch them back together.
        let mut is_err = vec![false; vals.len() as usize];
        for &e in &flat.errs {
            is_err[e as usize] = true;
        }
        let elems: Vec<u32> = (0..vals.len()).filter(|&i| !is_err[i as usize]).collect();
        let errors = pick(vals, &flat.errs);
        let out = if elems.is_empty() {
            errors
        } else {
            let elem_index: Vec<u32> = elems.iter().map(|&i| index[i as usize]).collect();
            let records = self.records_of(vec, k, pick(vals, &elems), &elem_index);
            let tags = is_err.iter().map(|&e| u32::from(e)).collect();
            stitch_vec(&Dynamic::new(tags, vec![records, errors]).into())
        };
        Flat {
            vals: Some(out),
            offsets: flat.offsets,
            errs: flat.errs,
        }
    }

    /// The records of `vec` whose slots are `index`, with field `k`
    /// replaced by `vals`, which has a value for each element of `index`.
    fn records_of(&self, vec: &Record, k: usize, vals: Any, index: &[u32]) -> Any {
        let fields = vec
            .fields
            .iter()
            .enumerate()
            .map(|(j, f)| if j == k { vals.clone() } else { pick(f, index) })
            .collect();
        apply(
            APPLY_NONE,
            &mut |vecs: &[Any]| Some(self.new_record(&vec.typ, vecs.to_vec())),
            fields,
        )
        .expect("the function drops nothing")
    }

    /// Go's `newRecord`: a record vector of the fields of `typ` whose values
    /// are `vecs`, where the type of each field is the type of its value.
    /// All `vecs` have the same length.  A field whose value is a plain
    /// none disappears, as in a record expression.
    fn new_record(&self, typ: &Type, vecs: Vec<Any>) -> Any {
        let n = vecs[0].len();
        let names = record_fields(typ);
        let mut fields = Vec::with_capacity(vecs.len());
        let mut out = Vec::with_capacity(vecs.len());
        for (j, vec) in vecs.into_iter().enumerate() {
            if is_none_vec(&vec) {
                continue;
            }
            fields.push(superdb::Field::new(names[j].name.as_str(), vec.typ()));
            out.push(vec);
        }
        // The field names come from a record type, so they're distinct
        // (Go's MustLookupTypeRecord).
        let typ = self
            .rctx
            .sctx
            .lookup_type_record(fields)
            .expect("distinct field names");
        Record::new(typ, out, n).into()
    }
}

impl Puller for Unnest {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        loop {
            let Some(vec) = self.parent.pull(done)? else {
                return Ok(None);
            };
            let vec = self.unnester.eval(&vec);
            // An unnested value may be a plain none (e.g., an element of
            // an array of type [int64|none]), which is dropped as for the
            // values operator.
            let record = !self.unnester.field.is_empty();
            let flat = self.unnester.flatten(&vec, record);
            if let Some(vec) = flat.vals.and_then(drop_plain_nones) {
                return Ok(Some(vec));
            }
        }
    }
}

/// The number of values that the value of `vec` at `slot` unnests to or, if
/// `field` is given, that the field of that name of the record there does.
fn unnested_len(mut vec: &Any, slot: u32, mut field: Option<&str>) -> u32 {
    let mut slot = slot as usize;
    loop {
        (vec, slot) = match vec {
            Any::Dynamic(d) => (
                &d.values[d.tags[slot] as usize],
                d.forward_tag_map()[slot] as usize,
            ),
            Any::Union(u) => (
                &u.values()[u.tags()[slot] as usize],
                u.forward_tag_map()[slot] as usize,
            ),
            Any::View(v) => (&v.any, v.index[slot] as usize),
            Any::Const(c) => (&c.any, 0),
            Any::Named(n) => (&n.any, slot),
            Any::Super(s) => (&s.values, slot),
            Any::Record(r) => {
                let Some(name) = field.take() else {
                    return 1;
                };
                match record_fields(&r.typ).iter().position(|f| f.name == name) {
                    Some(k) => (&r.fields[k], slot),
                    None => return 0,
                }
            }
            Any::Array(a) if field.is_none() => return a.offsets[slot + 1] - a.offsets[slot],
            Any::Set(s) if field.is_none() => return s.offsets[slot + 1] - s.offsets[slot],
            _ => return 1,
        };
    }
}

/// Go's `isFusedList`: whether `typ`, the type of a super value, has a
/// fused type that is an array or set type or a union of only array, set,
/// null, and missing types.  Any other value is defused before unnesting
/// so, e.g., the error for a non-array value has its defused value.
fn is_fused_list(typ: &Type) -> bool {
    let fused = superdb_vector::types::super_inner(typ);
    match view(type_under(fused)) {
        TypeView::Array(_) | TypeView::Set(_) => true,
        TypeView::Union(types) => types.iter().all(|t| {
            matches!(view(type_under(t)), TypeView::Array(_) | TypeView::Set(_))
                || *t == Type::NULL
                || *t == Type::MISSING
        }),
        _ => false,
    }
}

/// Go's `ripUnions`: `vec` with its unions, at any depth of Dynamics,
/// replaced by Dynamics.
fn rip_unions(vec: &Any) -> Any {
    apply(
        APPLY_RIP_UNIONS,
        &mut |vecs: &[Any]| Some(vecs[0].clone()),
        vec![vec.clone()],
    )
    .expect("the function drops nothing")
}
