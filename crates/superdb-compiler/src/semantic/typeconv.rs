//! Converting AST types to types in the translator's typedefs context.
//!
//! Go: the type half of `sup.Analyzer` (`sup/analyzer.go`), which the
//! translator holds as `t.types`: `LookupType`, `BindTypeScope` and
//! `convertType`.  Rust's SUP parser has its own AST, so this is a port
//! over the compiler's AST.

use std::collections::HashSet;

use superdb::{Field, Primitive, Type};

use super::Translator;
use super::package::map_type_refs;
use super::scope::quote;
use crate::ast;

type Result<T> = std::result::Result<T, String>;

impl Translator {
    /// Go's `Analyzer.LookupType`: the ID of AST type t in the typedefs
    /// context.
    pub fn lookup_ast_type(&mut self, t: &ast::Type) -> Result<u32> {
        let typ = self.convert_ast_type(t)?;
        Ok(typ.type_id())
    }

    /// Go's `Analyzer.BindTypeScope`: the ID of the type that each
    /// declaration binds or, if the declaration failed, its error, which is
    /// `None` if it failed only because it refers to another that did.  The
    /// names left unbound are added to `failed_type_names`.
    pub fn bind_type_scope(
        &mut self,
        decls: &[ast::TypeDecl],
    ) -> Vec<std::result::Result<u32, Option<String>>> {
        let mut patches = Vec::with_capacity(decls.len());
        let mut nameds = Vec::with_capacity(decls.len());
        let mut errors: Vec<Option<String>> = vec![None; decls.len()];
        for (k, d) in decls.iter().enumerate() {
            match self.defs.declare_type_named(&d.name.name) {
                Ok((named, patch)) => {
                    nameds.push(Some(named));
                    patches.push(patch);
                }
                Err(err) => {
                    errors[k] = Some(err.to_string());
                    nameds.push(None);
                    patches.push(None);
                }
            }
        }
        // Bind the names declared here before checking redeclarations of
        // names that were already bound so the latter's types may refer to
        // the former.
        let mut bound = vec![false; decls.len()];
        for (k, d) in decls.iter().enumerate() {
            let Some(patch) = patches[k].take() else {
                continue;
            };
            bound[k] = true;
            match self.convert_ast_type(&d.typ) {
                // Go bound a name whose declaration failed to missing, so
                // declaring it again as another type redefines it.
                Ok(inner)
                    if self.failed_type_names.contains(&d.name.name) && inner != Type::MISSING =>
                {
                    errors[k] = Some(format!("type {} redefined", quote(&d.name.name)));
                    drop(patch);
                }
                Err(err) => {
                    // Go binds the name to missing here.  Dropping the patch
                    // forgets it.
                    errors[k] = Some(err);
                    drop(patch);
                }
                Ok(inner) => {
                    if let Err(err) = self.defs.bind_type_named(patch, &inner) {
                        errors[k] = Some(err.to_string());
                    }
                }
            }
        }
        // A type that refers to one whose name was left unbound can't be used
        // either.
        let mut unbound: HashSet<&str> = HashSet::new();
        for (k, d) in decls.iter().enumerate() {
            if errors[k].is_some() {
                unbound.insert(&d.name.name);
            }
        }
        while !unbound.is_empty() {
            let n = unbound.len();
            for d in decls {
                if !unbound.contains(d.name.name.as_str()) && refers_to(&d.typ, &unbound) {
                    unbound.insert(&d.name.name);
                }
            }
            if unbound.len() == n {
                break;
            }
        }
        self.failed_type_names
            .extend(unbound.iter().map(|s| s.to_string()));
        for (k, d) in decls.iter().enumerate() {
            if errors[k].is_some() || bound[k] {
                continue;
            }
            let Some(named) = &nameds[k] else {
                continue;
            };
            match self.convert_ast_type(&d.typ) {
                Err(err) => errors[k] = Some(err),
                Ok(inner) => {
                    if *named.inner() != inner {
                        errors[k] = Some(format!("type {} redefined", quote(&d.name.name)));
                    }
                }
            }
        }
        decls
            .iter()
            .zip(errors)
            .zip(nameds)
            .map(|((d, err), named)| match named {
                Some(named) if err.is_none() && !unbound.contains(d.name.name.as_str()) => {
                    Ok(Type::Named(named).type_id())
                }
                _ => Err(err),
            })
            .collect()
    }

    fn convert_ast_type(&mut self, typ: &ast::Type) -> Result<Type> {
        super::grow(|| self.convert_ast_type_inner(typ))
    }

    fn convert_ast_type_inner(&mut self, typ: &ast::Type) -> Result<Type> {
        let defs = self.defs.clone();
        Ok(match typ {
            ast::Type::TypePrimitive(t) => match Primitive::from_name(&t.name) {
                Some(p) => Type::Primitive(p),
                None => return Err(format!("no such primitive type: {}", quote(&t.name))),
            },
            ast::Type::TypeRecord(t) => {
                let mut fields = Vec::with_capacity(t.fields.len());
                for f in &t.fields {
                    let mut ft = self.convert_ast_type(&f.typ)?;
                    if f.opt {
                        check_some_type(&ft)?;
                        ft = defs.optionize(&ft);
                    }
                    fields.push(Field::new(f.name.clone(), ft));
                }
                defs.lookup_type_record(fields).map_err(|e| e.to_string())?
            }
            ast::Type::TypeArray(t) => defs.lookup_type_array(&self.convert_ast_type(&t.typ)?),
            ast::Type::TypeSet(t) => defs.lookup_type_set(&self.convert_ast_type(&t.typ)?),
            ast::Type::TypeMap(t) => {
                let k = self.convert_ast_type(&t.key_type)?;
                let v = self.convert_ast_type(&t.val_type)?;
                defs.lookup_type_map(&k, &v)
            }
            ast::Type::TypeUnion(t) => {
                let mut types: Vec<Type> = Vec::with_capacity(t.types.len());
                for t in &t.types {
                    let t = self.convert_ast_type(t)?;
                    if types.contains(&t) {
                        return Err(format!(
                            "duplicate type in union: {}",
                            superdb::sup::format_type(&t)
                        ));
                    }
                    types.push(t);
                }
                match defs.lookup_type_union(&types) {
                    Some(t) => t,
                    None => return Err("anonymous union inside union".into()),
                }
            }
            ast::Type::TypeEnum(t) => {
                if t.symbols.is_empty() {
                    return Err("enum body is empty".into());
                }
                defs.lookup_type_enum(t.symbols.iter().map(|s| s.text.clone()).collect())
            }
            ast::Type::TypeError(t) => defs.lookup_type_error(&self.convert_ast_type(&t.typ)?),
            ast::Type::TypeRef(t) if self.package_types.contains_key(&t.name) => defs
                .translate_type(&self.package_types[&t.name])
                .map_err(|e| e.to_string())?,
            ast::Type::TypeRef(t) => match defs.lookup_by_name(&t.name) {
                Some(t) => t,
                // Go's context has it, bound to missing.
                None if self.failed_type_names.contains(&t.name) => Type::MISSING,
                None => return Err(format!("no such type name: {}", quote(&t.name))),
            },
            ast::Type::TypeSuper(t) => {
                let inner = self.convert_ast_type(&t.typ)?;
                defs.lookup_type_super(&inner).map_err(|e| e.to_string())?
            }
            ast::Type::TypeDecimal(t) => {
                superdb::check_decimal(t.precision as u64, t.scale as u64)
                    .map_err(|e| e.to_string())?;
                defs.lookup_type_decimal(t.precision as u32, t.scale as u32)
            }
            ast::Type::TypeTableRef(t) => {
                let table = parse_uuid(&t.table)?;
                let key = self.convert_ast_type(&t.typ)?;
                defs.lookup_type_ref(&table, &key)
            }
            ast::Type::TypeOption(t) => {
                let inner = self.convert_ast_type(&t.typ)?;
                check_some_type(&inner)?;
                // Unlike an optional field's type, an option's type can't
                // be an option type, named or not.
                if inner.is_option_type() {
                    return Err(format!(
                        "option some type cannot be type {}",
                        superdb::sup::format_type(inner.under())
                    ));
                }
                defs.lookup_type_option(&inner)
            }
            ast::Type::DateTypeHack(_) => {
                return Err("unknown type in Analyzer.convertType: *ast.DateTypeHack".into());
            }
        })
    }
}

fn refers_to(typ: &ast::Type, names: &HashSet<&str>) -> bool {
    let mut found = false;
    map_type_refs(typ, &mut |r| {
        found |= names.contains(r.name.as_str());
        r.name.clone()
    });
    found
}

fn check_some_type(t: &Type) -> Result<()> {
    // Go's TypeUnder of a named type that isn't bound yet (as in a
    // recursive declaration) is nil.
    let mut under = t;
    loop {
        match under {
            Type::Named(n) => match n.try_inner() {
                Some(inner) => under = inner,
                None => return Ok(()),
            },
            Type::Ref(r) => under = &r.1,
            _ => break,
        }
    }
    if *under == Type::MISSING || *under == Type::NONE {
        return Err(format!(
            "option some type cannot be type {}",
            superdb::sup::format_type(under)
        ));
    }
    Ok(())
}

/// Go's `uuid.Parse` for the canonical form.
fn parse_uuid(s: &str) -> Result<[u8; 16]> {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    if s.len() != 36 {
        return Err(format!("invalid UUID length: {}", s.len()));
    }
    let b = s.as_bytes();
    if b[8] != b'-' || b[13] != b'-' || b[18] != b'-' || b[23] != b'-' || hex.len() != 32 {
        return Err("invalid UUID format".into());
    }
    let mut out = [0u8; 16];
    for (k, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&hex[2 * k..2 * k + 2], 16)
            .map_err(|_| "invalid UUID format".to_string())?;
    }
    Ok(out)
}
