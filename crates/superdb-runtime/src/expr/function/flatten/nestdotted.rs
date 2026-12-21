//! Nesting the dotted field names of a record (Go's `runtime/expr/function`
//! `nestdotted.go`).

use std::sync::Arc;

use superdb::Type;
use superdb_vector::types::{TypeView, type_under, view};
use superdb_vector::{Any, Error as ErrorVec, RecordBuilder, pick, under, unwrap_view_or_const};

use crate::context::Context;
use crate::expr::function::Function;

/// Go's `NestDotted`: a record whose fields with dotted names, e.g.,
/// "a.b", become nested records.
pub struct NestDotted {
    rctx: Arc<Context>,
}

impl NestDotted {
    pub(super) fn new(rctx: &Arc<Context>) -> NestDotted {
        NestDotted { rctx: rctx.clone() }
    }

    /// Go's `getBuilder`: a builder of the nested records or `None` if no
    /// field name is dotted.
    fn get_builder(&self, typ: &Type) -> Result<Option<RecordBuilder>, String> {
        let TypeView::Record(fields) = view(type_under(typ)) else {
            return Ok(None);
        };
        let mut found_dotted = false;
        let mut paths = Vec::with_capacity(fields.len());
        for f in fields {
            let dotted: Vec<String> = f.name.split('.').map(str::to_string).collect();
            if dotted.len() > 1 {
                found_dotted = true;
            }
            paths.push(dotted);
        }
        if !found_dotted {
            return Ok(None);
        }
        RecordBuilder::new(&self.rctx.sctx, &paths)
            .map(Some)
            .map_err(|err| err.to_string())
    }
}

impl Function for NestDotted {
    fn call(&mut self, args: &[Any]) -> Any {
        let sctx = &self.rctx.sctx;
        let arg = &args[args.len() - 1];
        let vec = under(arg);
        if vec.typ() == Type::NULL {
            return vec.clone();
        }
        let (vec, index) = unwrap_view_or_const(vec);
        let Any::Record(record) = vec else {
            return ErrorVec::new_wrapped(sctx, "nest_dotted: non-record value", arg).into();
        };
        let b = match self.get_builder(&record.typ) {
            Ok(Some(b)) => b,
            Ok(None) => return arg.clone(),
            Err(err) => {
                return ErrorVec::new_wrapped(sctx, &format!("nest_dotted: {err}"), arg).into();
            }
        };
        let out: Any = b.build(&record.fields).into();
        match index {
            Some(index) => pick(&out, &index),
            None => out,
        }
    }
}
