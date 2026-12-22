//! INSERT's assignment of values to a table's columns (Go's
//! `runtime/exec/insert.go`).

use std::collections::HashMap;
use std::sync::Arc;

use superdb::{Field, Type, Value};
use superdb_runtime::context::Context;
use superdb_runtime::error::{Error, Result};
use superdb_runtime::expr::call::Call;
use superdb_runtime::expr::literalcast::new_literal_cast;
use superdb_runtime::expr::{BoxEval, Literal, This, function};
use superdb_runtime::vio::Puller;
use superdb_vector::{
    APPLY_RIP_SUPERS, APPLY_RIP_UNIONS, Any, Const, Kind, Named, Null, Record, apply, pick,
    to_value, under,
};

/// Gives the records of an INSERT the SQL semantics of assigning their
/// fields positionally to the target columns, i.e., the explicit column
/// list of the INSERT or else all the table's columns (Go's
/// `insertShaper`).  For a table with a record type, a shaped record has
/// all of the table's columns in the table's order, where each value is
/// cast to the column's type and columns without values are null.
pub(super) struct InsertShaper {
    rctx: Arc<Context>,
    named: Option<Type>,
    /// The table's record type, if it has one.
    columns: Option<Vec<Field>>,
    targets: Vec<String>,
    casters: HashMap<String, BoxEval>,
}

/// Go's `%q`.
fn quote(s: &str) -> String {
    superdb_sio::go_quote(s.as_bytes())
}

impl InsertShaper {
    /// Go's `newInsertShaper`: `None` if values are inserted as they are.
    pub(super) fn new(
        rctx: &Arc<Context>,
        constraint: Option<&Type>,
        cols: Vec<String>,
    ) -> std::result::Result<Option<InsertShaper>, String> {
        if constraint.is_none() && cols.is_empty() {
            // The table has no type and there are no columns to assign so
            // the values are inserted as is.
            return Ok(None);
        }
        let mut s = InsertShaper {
            rctx: rctx.clone(),
            named: None,
            columns: None,
            targets: cols.clone(),
            casters: HashMap::new(),
        };
        if let Some(constraint) = constraint {
            let Some(columns) = constraint.under().fields() else {
                if !cols.is_empty() {
                    return Err(format!(
                        "INSERT column list requires a table of record type (table type is {})",
                        superdb::sup::format_type(constraint)
                    ));
                }
                // The table type isn't a record type so the values are
                // inserted as is.
                return Ok(None);
            };
            if constraint.is_named() {
                s.named = Some(constraint.clone());
            }
            for f in columns {
                if let Some(caster) = new_caster(rctx, &f.ty) {
                    s.casters.insert(f.name.clone(), caster);
                }
            }
            if cols.is_empty() {
                s.targets = columns.iter().map(|f| f.name.clone()).collect();
            }
            for col in &cols {
                if !columns.iter().any(|f| &f.name == col) {
                    return Err(format!(
                        "INSERT column {} is not in table type {}",
                        quote(col),
                        superdb::sup::format_type(constraint)
                    ));
                }
            }
            s.columns = Some(columns.to_vec());
        }
        for (k, col) in s.targets.iter().enumerate() {
            if s.targets[..k].contains(col) {
                return Err(format!(
                    "INSERT column {} specified more than once",
                    quote(col)
                ));
            }
        }
        Ok(Some(s))
    }

    /// Shapes the vectors `parent` pulls.
    pub(super) fn puller<'a>(self, parent: &'a mut dyn Puller) -> ShaperPuller<'a> {
        ShaperPuller {
            shaper: self,
            parent,
        }
    }

    /// Go's `shapeAny`: shapes the records in `vec` after ripping it into
    /// vectors of a single type.
    fn shape_any(&mut self, vec: &Any) -> Result<Any> {
        let mut err = None;
        let mut f = |vecs: &[Any]| {
            if err.is_some() {
                return Some(vecs[0].clone());
            }
            match self.shape(&vecs[0]) {
                Ok(out) => Some(out),
                Err(e) => {
                    err = Some(e);
                    Some(vecs[0].clone())
                }
            }
        };
        let out = apply(
            APPLY_RIP_SUPERS | APPLY_RIP_UNIONS,
            &mut f,
            vec![vec.clone()],
        );
        if let Some(e) = err {
            return Err(e);
        }
        Ok(out.expect("a vector"))
    }

    /// Go's `shape`.
    fn shape(&mut self, vec: &Any) -> Result<Any> {
        match under(vec) {
            Any::Record(rec) => self.shape_record(rec),
            Any::View(view) => {
                // Shape only the values in the view (e.g., those that
                // passed a filter) as the others might not be valid for
                // the columns.
                if let Any::Record(rec) = under(&view.any) {
                    let fields = rec.fields.iter().map(|f| pick(f, &view.index)).collect();
                    let rec = Record::new(rec.typ.clone(), fields, view.index.len() as u32);
                    return self.shape_record(&rec);
                }
                let picked = pick(&view.any, &view.index);
                if matches!(picked, Any::View(_)) {
                    return Err(not_records(vec));
                }
                self.shape_any(&picked)
            }
            Any::Const(c) => {
                let out = self.shape_any(&c.any)?;
                Ok(Const::new(out, vec.len()).into())
            }
            Any::Error(_) => Err(Error::new(format!(
                "INSERT value is an error: {}",
                first_value(vec)
            ))),
            _ => Err(not_records(vec)),
        }
    }

    /// Go's `shapeRecord`.
    fn shape_record(&mut self, rec: &Record) -> Result<Any> {
        let sctx = self.rctx.sctx.clone();
        let fields = rec.typ.under().fields().unwrap_or_default().to_vec();
        if fields.len() > self.targets.len() {
            return Err(Error::new(format!(
                "INSERT has more expressions ({}) than target columns ({})",
                fields.len(),
                self.targets.len()
            )));
        }
        let n = rec.len();
        let Some(columns) = &self.columns else {
            // The table has no type so just rename the fields.
            let renamed = fields
                .iter()
                .zip(&self.targets)
                .map(|(f, name)| Field::new(name.clone(), f.ty.clone()))
                .collect();
            let typ = sctx.lookup_type_record(renamed)?;
            return Ok(Record::new(typ, rec.fields.clone(), n).into());
        };
        let assigned: HashMap<&str, &Any> = self
            .targets
            .iter()
            .zip(&rec.fields)
            .map(|(name, f)| (name.as_str(), f))
            .collect();
        let mut out_fields = Vec::new();
        let mut vecs = Vec::new();
        for col in columns {
            let vec = match assigned.get(col.name.as_str()) {
                None => {
                    if !admits_null(&col.ty) {
                        return Err(Error::new(format!(
                            "INSERT has no value for NOT NULL column {}",
                            quote(&col.name)
                        )));
                    }
                    Null::new(n).into()
                }
                Some(&vec) => {
                    if !admits_null(&col.ty) && has_kind(vec, Kind::Null) {
                        return Err(Error::new(format!(
                            "INSERT of null into NOT NULL column {}",
                            quote(&col.name)
                        )));
                    }
                    match self.casters.get_mut(&col.name) {
                        Some(caster) => {
                            let vec = caster.eval(vec);
                            self.rctx.check_unsupported()?;
                            if let Some(e) = check_cast(&vec) {
                                return Err(Error::new(format!(
                                    "INSERT column {}: {e}",
                                    quote(&col.name)
                                )));
                            }
                            vec
                        }
                        None => vec.clone(),
                    }
                }
            };
            out_fields.push(Field::new(col.name.clone(), vec.typ()));
            vecs.push(vec);
        }
        let typ = sctx.lookup_type_record(out_fields)?;
        let out: Any = Record::new(typ, vecs, n).into();
        Ok(match &self.named {
            Some(named) => Named::new(named.clone(), out).into(),
            None => out,
        })
    }
}

/// Go's error for a value that isn't a record.
fn not_records(vec: &Any) -> Error {
    Error::new(format!(
        "INSERT values must be records to assign columns: encountered {}",
        first_value(vec)
    ))
}

/// Go's `newCaster`: an evaluator casting values to the type of a column
/// of type `typ`, ignoring any null in `typ`, or `None` if values aren't
/// cast (i.e., `typ` is a union of several types other than null).
fn new_caster(rctx: &Arc<Context>, typ: &Type) -> Option<BoxEval> {
    let mut typ = typ.clone();
    if let Type::Union(members) = &typ {
        let types: Vec<&Type> = members.iter().filter(|t| **t != Type::NULL).collect();
        if types.len() != 1 {
            return None;
        }
        typ = types[0].clone();
    }
    let lit = Value::Type(typ.clone());
    if typ.id() < superdb::FIRST_COMPLEX_ID
        && let Ok(cast) = new_literal_cast(rctx, Box::new(This), &lit)
    {
        return Some(cast);
    }
    let func = function::new(rctx, "cast", 2).ok()?;
    let lit: BoxEval = Box::new(Literal::new(&rctx.sctx, lit));
    Some(Box::new(Call::new(rctx, func, vec![Box::new(This), lit])))
}

/// Go's `admitsNull`.
fn admits_null(typ: &Type) -> bool {
    match typ {
        Type::Union(members) => members.contains(&Type::NULL),
        t => *t == Type::NULL,
    }
}

/// Go's `hasKind`.
fn has_kind(vec: &Any, kind: Kind) -> bool {
    let mut found = false;
    let mut f = |vecs: &[Any]| {
        if vecs[0].kind() == kind && !vecs[0].is_empty() {
            found = true;
        }
        Some(vecs[0].clone())
    };
    apply(APPLY_RIP_UNIONS, &mut f, vec![vec.clone()]);
    found
}

/// Go's `checkCast`: the first error value in `vec` (i.e., from a failed
/// cast), formatted.
fn check_cast(vec: &Any) -> Option<String> {
    let mut err = None;
    let mut f = |vecs: &[Any]| {
        if err.is_none() && vecs[0].kind() == Kind::Error && !vecs[0].is_empty() {
            err = Some(first_value(&vecs[0]));
        }
        Some(vecs[0].clone())
    };
    apply(APPLY_RIP_UNIONS, &mut f, vec![vec.clone()]);
    err
}

/// Go's `firstValue`.
fn first_value(vec: &Any) -> String {
    match to_value(vec, 0) {
        Ok(v) => superdb::sup::format_value(&v),
        Err(e) => e.to_string(),
    }
}

/// Go's `shaperPuller`.
pub(super) struct ShaperPuller<'a> {
    shaper: InsertShaper,
    parent: &'a mut dyn Puller,
}

impl Puller for ShaperPuller<'_> {
    fn pull(&mut self, done: bool) -> Result<Option<Any>> {
        match self.parent.pull(done)? {
            Some(vec) => self.shaper.shape_any(&vec).map(Some),
            None => Ok(None),
        }
    }
}
