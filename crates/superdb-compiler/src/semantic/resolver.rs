//! Function resolution.
//!
//! Go: `compiler/semantic/resolver.go`.  Go's funcDefs are shared
//! pointers; here they live in `funcs` (by tag) and a decl's variants are
//! their tags.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use superdb::{Field, Type};

use super::scope::{Entry, Scope, ScopeRef, quote};
use super::sem::{self, Node};
use super::{Translator, functions};
use crate::ast;

/// Go's `funcDef`: a unique lambda-unraveled instance of a function.
#[derive(Clone, Debug)]
pub struct FuncDef {
    pub tag: String,
    /// original name in decl or "lambda" (for errors)
    pub name: String,
    /// params of args without any lambda args
    pub params: Vec<String>,
    pub lambdas: Vec<Lambda>,
    pub body: Option<sem::Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lambda {
    /// parameter name this lambda arg appeared as
    pub param: String,
    /// position in the formal parameters list of the function
    pub pos: usize,
    /// declaration ID (or built-in) of the function value
    pub id: String,
}

/// Go's `funcDecl`.
pub struct FuncDecl {
    pub id: String,
    pub name: String,
    pub lambda: Arc<ast::LambdaExpr>,
    pub scope: ScopeRef,
    pub variants: Vec<String>,
}

pub struct Resolver {
    /// decl id to funcDecl
    pub decls: HashMap<String, FuncDecl>,
    /// call tag to funcDef
    pub funcs: BTreeMap<String, FuncDef>,
    /// decl id of fixed func to call tag
    pub fixed: HashMap<String, String>,
    pub ntag: usize,
}

impl Resolver {
    pub fn new() -> Resolver {
        Resolver {
            decls: HashMap::new(),
            funcs: BTreeMap::new(),
            fixed: HashMap::new(),
            ntag: 0,
        }
    }

    pub fn new_func_decl(
        &mut self,
        name: &str,
        lambda: Arc<ast::LambdaExpr>,
        s: ScopeRef,
    ) -> String {
        // decl IDs give us an id for sem.FuncRef, which can then be turned back
        // into a funcDecl with decls
        let id = self.decls.len().to_string();
        self.decls.insert(
            id.clone(),
            FuncDecl {
                id: id.clone(),
                name: name.to_string(),
                lambda,
                scope: s,
                variants: Vec::new(),
            },
        );
        id
    }

    fn next_tag(&mut self) -> String {
        let tag = self.ntag.to_string();
        self.ntag += 1;
        tag
    }

    fn lookup_variant(&self, id: &str, lambdas: &[Lambda]) -> Option<String> {
        let d = &self.decls[id];
        for tag in &d.variants {
            if match_variant(&self.funcs[tag], lambdas) {
                return Some(tag.clone());
            }
        }
        None
    }
}

impl Default for Resolver {
    fn default() -> Self {
        Self::new()
    }
}

fn match_variant(def: &FuncDef, lambdas: &[Lambda]) -> bool {
    if def.lambdas.len() != lambdas.len() {
        return false;
    }
    for (k, lambda) in lambdas.iter().enumerate() {
        if lambda.pos != def.lambdas[k].pos || lambda.id != def.lambdas[k].id {
            return false;
        }
    }
    true
}

pub fn is_builtin(tag: &str) -> bool {
    // Go: strconv.Atoi(tag) fails.
    go_atoi(tag).is_none()
}

/// Go's `strconv.Atoi`, which takes an optional sign.
pub fn go_atoi(s: &str) -> Option<i64> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok()
}

impl Translator {
    pub fn resolve_call(
        &mut self,
        n: Node,
        id: &str,
        args: Vec<sem::Expr>,
        arg_types: &[Type],
    ) -> (sem::Expr, Type) {
        if is_builtin(id) {
            // Check argument count here for builtin functions.
            if let Err(err) = functions::check_new(id, args.len()) {
                self.error(n, err);
                return (sem::Expr::bad(), self.unknown());
            }
            // Type checking of functions is TBD.  Return unknown for now.
            return (sem::new_call(n, id, args), self.unknown());
        }
        self.must_resolve_call(n, id, args, arg_types)
    }

    pub fn must_resolve_call(
        &mut self,
        n: Node,
        id: &str,
        args: Vec<sem::Expr>,
        arg_types: &[Type],
    ) -> (sem::Expr, Type) {
        let (decl_params, dname) = {
            let d = self
                .resolver
                .decls
                .get(id)
                .expect("unknown function decl id");
            (
                d.lambda
                    .params
                    .iter()
                    .map(|p| p.name.clone())
                    .collect::<Vec<_>>(),
                d.name.clone(),
            )
        };
        if decl_params.len() != args.len() {
            self.error(
                n,
                format!(
                    "{}: expected {} params but called with {}",
                    quote(&dname),
                    decl_params.len(),
                    args.len()
                ),
            );
            return (sem::Expr::bad(), self.unknown());
        }
        let mut params = Vec::new();
        let mut exprs = Vec::new();
        let mut lambdas = Vec::new();
        let mut fields = Vec::new();
        for (k, arg) in args.iter().enumerate() {
            if let sem::Expr::FuncRef(f) = arg {
                lambdas.push(Lambda {
                    param: decl_params[k].clone(),
                    pos: k,
                    id: f.id.clone(),
                });
                continue;
            }
            params.push(decl_params[k].clone());
            exprs.push(arg.clone());
            fields.push(Field::new(decl_params[k].clone(), arg_types[k].clone()));
        }
        // Duplicate parameters were reported where the function was
        // declared (Go panics here).
        let Ok(arg_type) = self.sctx.lookup_type_record(fields) else {
            return (sem::Expr::bad(), self.unknown());
        };
        if decl_params.len() == params.len() {
            // No need to specialize this call since no function args are being passed.
            let (tag, typ) = self.lookup_fixed(id, &arg_type);
            return (sem::Expr::Call(sem::CallExpr { node: n, tag, args }), typ);
        }
        let tag = self.get_variant(id, params, lambdas, &arg_type);
        (
            sem::Expr::Call(sem::CallExpr {
                node: n,
                tag,
                args: exprs,
            }),
            self.unknown(),
        )
    }

    fn func_scope(&self, id: &str) -> (ScopeRef, Arc<ast::LambdaExpr>) {
        let d = &self.resolver.decls[id];
        (d.scope.clone(), d.lambda.clone())
    }

    fn resolve_variant(&mut self, id: &str, tag: &str, in_type: &Type) {
        let (dscope, lambda) = self.func_scope(id);
        let save = std::mem::replace(&mut self.scope, Scope::new(Some(dscope)));
        self.enter_scope();
        let (lambdas, params) = {
            let v = &self.resolver.funcs[tag];
            (v.lambdas.clone(), v.params.clone())
        };
        for l in &lambdas {
            let _ = self.bind_symbol(
                &l.param,
                Entry::FuncParamLambda {
                    param: l.param.clone(),
                    id: l.id.clone(),
                },
            );
        }
        for param in &params {
            let _ = self.bind_symbol(param, Entry::FuncParamValue);
        }
        let (body, _) = self.expr(&lambda.expr, in_type);
        self.resolver.funcs.get_mut(tag).expect("variant").body = Some(body);
        self.exit_scope();
        self.scope = save;
    }

    fn resolve_fixed(&mut self, id: &str, tag: &str, _in_type: &Type) -> FuncDef {
        let (dscope, lambda) = self.func_scope(id);
        let name = self.resolver.decls[id].name.clone();
        let save = std::mem::replace(&mut self.scope, Scope::new(Some(dscope)));
        self.enter_scope();
        let params: Vec<String> = lambda.params.iter().map(|p| p.name.clone()).collect();
        for param in &params {
            let _ = self.bind_symbol(param, Entry::FuncParamValue);
        }
        let unknown = self.unknown();
        let (body, _) = self.expr(&lambda.expr, &unknown); //XXX need type
        self.exit_scope();
        self.scope = save;
        FuncDef {
            tag: tag.to_string(),
            name,
            params,
            lambdas: Vec::new(),
            body: Some(body),
        }
    }

    fn lookup_fixed(&mut self, id: &str, in_type: &Type) -> (String, Type) {
        if let Some(tag) = self.resolver.fixed.get(id).cloned() {
            if let Some(body) = self.resolver.funcs.get(&tag).map(|f| f.body.clone()) {
                let typ = match body {
                    Some(b) => self.ck_expr(in_type, &b),
                    None => self.unknown(),
                };
                return (tag, typ);
            }
            // This function is recursive so we can't know its type here.
            // At some point, we will add function prototypes so type checking
            // can work more completely on recursive functions.
            return (tag, self.unknown());
        }
        let tag = self.resolver.next_tag();
        // Install this binding up front to block recursion.
        self.resolver.fixed.insert(id.to_string(), tag.clone());
        let def = self.resolve_fixed(id, &tag, in_type);
        let body = def.body.clone();
        self.resolver.funcs.insert(tag.clone(), def);
        let typ = match body {
            Some(b) => self.ck_expr(in_type, &b),
            None => self.unknown(),
        };
        (tag, typ)
    }

    fn get_variant(
        &mut self,
        id: &str,
        params: Vec<String>,
        lambdas: Vec<Lambda>,
        in_type: &Type,
    ) -> String {
        if let Some(tag) = self.resolver.lookup_variant(id, &lambdas) {
            return tag;
        }
        let tag = self.resolver.next_tag();
        let name = self.resolver.decls[id].name.clone();
        let variant = FuncDef {
            tag: tag.clone(),
            name,
            params,
            lambdas,
            body: None, // body needs to be resolved
        };
        self.resolver.funcs.insert(tag.clone(), variant);
        // We put the variant in the decl before resolving the body to stop recursion.
        self.resolver
            .decls
            .get_mut(id)
            .expect("decl")
            .variants
            .push(tag.clone());
        // Resolve the body here.
        self.resolve_variant(id, &tag, in_type);
        tag
    }
}
