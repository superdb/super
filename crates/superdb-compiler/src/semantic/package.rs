use std::collections::HashSet;
use std::sync::Arc;

use superdb::Type;

use super::scope::{Entry, Scope, ScopeRef, quote};
use super::sem::{self, Node};
use super::{OpDecl, Translator, bad_type};
use crate::ast;

/// What an imported package's name is bound to.
#[derive(Clone)]
pub struct PackageRef {
    pub name: String,
    /// The package's index in the AST's packages or `None` if the import
    /// failed.
    pub index: Option<usize>,
}

impl Translator {
    pub fn import_decl(&mut self, d: &Arc<ast::ImportDecl>) {
        self.has_imports = true;
        let index = self.ast.package_index(d);
        let name = match (&d.alias, index) {
            (Some(alias), _) => alias.name.clone(),
            (None, Some(i)) => self.package_name(i).to_string(),
            (None, None) => d.name.clone(),
        };
        if index.is_none() {
            let what = if d.path.is_empty() { &d.name } else { &d.path };
            self.error(
                d.loc,
                format!(
                    "cannot import {}: packages are not available here",
                    quote(what)
                ),
            );
        }
        if name.is_empty() {
            return;
        }
        if name == "this" {
            self.error(d.loc, "cannot import a package as \"this\"");
            return;
        }
        let entry = Entry::Package(PackageRef {
            name: name.clone(),
            index,
        });
        if let Err(err) = self.bind_symbol(&name, entry) {
            self.error(d.loc, err);
        }
        if let Some(i) = index {
            // Bind the package's declarations now so errors in them are
            // reported even if the importer doesn't use them.
            self.package_scope(i);
        }
    }

    fn package_name(&self, i: usize) -> &str {
        &self.ast.packages()[i].package.name
    }

    /// The scope of the package's declarations, which are translated on first
    /// use.  It has no parent, so the declarations can't see the importer's.
    fn package_scope(&mut self, i: usize) -> ScopeRef {
        if let Some(s) = self.package_scopes.get(&i) {
            return s.clone();
        }
        let s = Scope::new(None);
        s.borrow_mut().package = Some(i);
        self.package_scopes.insert(i, s.clone());
        let decls = self.ast.packages()[i].decls.clone();
        let save = std::mem::replace(&mut self.scope, s.clone());
        self.decls(&decls);
        self.scope = save;
        s
    }

    fn lookup_package(&self, name: &str) -> Option<PackageRef> {
        // Most queries import nothing, so save them the lookup.
        if !self.has_imports {
            return None;
        }
        match self.lookup_entry(name) {
            Some(Entry::Package(r)) => Some(r),
            _ => None,
        }
    }

    /// The package bound to `name`, which is used where a value may appear.  In
    /// SQL, a table named `name` hides the package.
    pub fn lookup_value_package(&self, name: &str) -> Option<PackageRef> {
        let r = self.lookup_package(name)?;
        (!self.is_named_table(name)).then_some(r)
    }

    /// Reports whether the query gives `name` to a table that an expression can
    /// refer to here.
    pub fn is_named_table(&self, name: &str) -> bool {
        self.on_sql_rows && self.sql_scope().is_some_and(|s| s.has_named_table(name))
    }

    /// The package whose declarations enclose the current scope.
    pub fn enclosing_package(&self) -> Option<usize> {
        let mut scope = Some(self.scope.clone());
        while let Some(s) = scope {
            let s = s.borrow();
            if s.package.is_some() {
                return s.package;
            }
            scope = s.parent.clone();
        }
        None
    }

    /// The symbol table entry of the member `name` of the package `r`.  If
    /// there's no such member, reports an error and returns `None`.
    pub fn package_member(&mut self, n: Node, r: &PackageRef, name: &str) -> Option<Entry> {
        // If the import failed, that was reported.
        let scope = self.package_scope(r.index?);
        let entry = scope.borrow().symbols.get(name).cloned();
        match entry {
            None | Some(Entry::Package(_)) => {
                self.error(
                    n,
                    format!("package {} has no member {}", quote(&r.name), quote(name)),
                );
                None
            }
            entry => entry,
        }
    }

    pub fn package_expr(
        &mut self,
        n: Node,
        r: &PackageRef,
        name: &str,
        in_type: &Type,
    ) -> (sem::Expr, Type) {
        let bad = (sem::Expr::bad(), self.unknown());
        let Some(entry) = self.package_member(n, r, name) else {
            return bad;
        };
        let member = format!("{}.{name}", r.name);
        match entry {
            Entry::ConstDecl(c) => {
                let e = self.resolve_const_decl(&c);
                let typ = self.ck_expr(in_type, &e);
                return (e, typ);
            }
            Entry::QueryDecl(q) => {
                let Some((seq, typ)) = self.resolve_query_decl(&q) else {
                    return bad;
                };
                let (q, typ) = self.new_subquery_expr(n, false, false, seq, &typ);
                return (sem::Expr::Subquery(q), typ);
            }
            Entry::Expr(e @ sem::Expr::Type(_)) => return (e, Type::TYPE),
            Entry::FuncDecl(_) => self.error(
                n,
                format!(
                    "function {member} referenced but not called (consider &{member} to create a function value)"
                ),
            ),
            Entry::OpDecl(_) => self.error(n, format!("operator {member} used as a value")),
            _ => self.error(n, format!("{member} cannot be used as a value")),
        }
        bad
    }

    /// The package and the name of the member that the dot expression `e` refers
    /// to, if it's a package's name and a plain identifier.
    pub fn package_of_dot<'a>(&self, e: &'a ast::Expr) -> Option<(PackageRef, &'a str)> {
        if let ast::Expr::BinaryExpr(dot) = e
            && dot.op == "."
            && let ast::Expr::IDExpr(lhs) = &dot.lhs
            && let ast::Expr::IDExpr(rhs) = &dot.rhs
        {
            return Some((self.lookup_value_package(&lhs.id.name)?, &rhs.id.name));
        }
        None
    }

    /// The package and the function's name of a call like `package.func(args)`.
    pub fn package_of_call<'a>(
        &self,
        call: &'a ast::CallExpr,
    ) -> Option<(PackageRef, &'a ast::FuncNameExpr)> {
        if call.method
            && let ast::Expr::FuncNameExpr(f) = &call.func
            && let Some(ast::Expr::IDExpr(id)) = call.args.first()
        {
            return Some((self.lookup_value_package(&id.id.name)?, f));
        }
        None
    }

    pub fn package_call(
        &mut self,
        call: &ast::CallExpr,
        r: &PackageRef,
        f: &ast::FuncNameExpr,
        in_type: &Type,
    ) -> (sem::Expr, Type) {
        let bad = (sem::Expr::bad(), self.unknown());
        let args = &call.args[1..];
        match self.package_member(f.loc, r, &f.name) {
            None => bad,
            Some(Entry::FuncDecl(id)) => {
                let (args, arg_types) = self.exprs(args, in_type);
                self.must_resolve_call(call.loc, &id, args, &arg_types)
            }
            Some(Entry::OpDecl(decl)) => self
                .op_subquery(call.loc, &decl, args, in_type)
                .map_or(bad, |(q, typ)| (sem::Expr::Subquery(q), typ)),
            Some(_) => {
                self.error(call.loc, format!("{}.{} is not a function", r.name, f.name));
                bad
            }
        }
    }

    pub fn package_func_ref(&mut self, f: &ast::FuncNameExpr) -> (sem::Expr, Type) {
        let bad = (sem::Expr::bad(), self.unknown());
        let Some(r) = self.lookup_package(&f.package) else {
            self.error(
                f.loc,
                format!("no imported package named {}", quote(&f.package)),
            );
            return bad;
        };
        match self.package_member(f.loc, &r, &f.name) {
            None => bad,
            Some(Entry::FuncDecl(id)) => (
                sem::Expr::FuncRef(sem::FuncRef { node: f.loc, id }),
                self.unknown(),
            ),
            Some(_) => {
                self.error(f.loc, format!("{}.{} is not a function", f.package, f.name));
                bad
            }
        }
    }

    /// The declaration of the operator of `package` that `call` names.  If there's
    /// none, reports an error and returns `None`.
    pub fn package_op(
        &mut self,
        call: &ast::CallOp,
        package: &ast::ID,
    ) -> Option<std::rc::Rc<std::cell::RefCell<OpDecl>>> {
        let Some(r) = self.lookup_package(&package.name) else {
            self.error(
                package.loc,
                format!("no imported package named {}", quote(&package.name)),
            );
            return None;
        };
        match self.package_member(call.loc, &r, &call.name.name)? {
            Entry::OpDecl(decl) => Some(decl),
            _ => {
                self.error(
                    call.loc,
                    format!("{}.{} is not an operator", package.name, call.name.name),
                );
                None
            }
        }
    }

    /// Translates the pipe operator `e` if it's a package's operator without
    /// arguments or a package's named query.
    pub fn package_op_shortcut(
        &mut self,
        e: &ast::Expr,
        in_type: &Type,
    ) -> Option<(sem::Seq, Type)> {
        let (r, name) = self.package_of_dot(e)?;
        let loc = super::Located::loc(e);
        match self.package_member(loc, &r, name) {
            None => Some((vec![sem::Op::bad()], bad_type())),
            Some(Entry::OpDecl(decl)) if decl.borrow().bad => {
                Some((vec![sem::Op::bad()], bad_type()))
            }
            Some(Entry::OpDecl(decl)) => Some(self.user_op(loc, &decl, &[], in_type)),
            Some(Entry::QueryDecl(q)) => self.resolve_query_decl(&q),
            Some(_) => None,
        }
    }

    /// The name in the query of a type declared as `name` in the current scope,
    /// which for a type declared in a package is the package's name, a
    /// dot, and `name`.
    pub fn type_name(&self, name: &str) -> String {
        match self.enclosing_package() {
            Some(i) => format!("{}.{name}", self.package_name(i)),
            None => name.to_string(),
        }
    }

    /// Like [`Translator::bind_type_scope`] for declarations of package `i`, whose
    /// types belong to a scope of their own so that they're distinct from those
    /// of the query, its data, and other packages.
    pub fn bind_package_types(
        &mut self,
        i: usize,
        decls: &[ast::TypeDecl],
    ) -> Vec<Result<u32, Option<String>>> {
        // A type can't be declared in a scope before its definition is known,
        // so bind the declarations, which may be recursive, in a context of
        // their own first.
        let defs = std::mem::replace(&mut self.defs, superdb::Context::new());
        let failed = self.failed_type_names.clone();
        self.failed_type_names.retain(|name| name.contains('.'));
        let results = self.bind_type_scope(decls);
        self.failed_type_names = failed;
        let local = std::mem::replace(&mut self.defs, defs);
        let types: Vec<Type> = results
            .iter()
            .flatten()
            .map(|&id| local.lookup_type(id).expect("bound type"))
            .collect();
        let scope = &self.ast.packages()[i].package.scope;
        let scoped = self.defs.lookup_types_in_scope(scope, &types);
        let mut scoped = match scoped {
            Ok(types) => types.into_iter().map(Ok).collect::<Vec<_>>(),
            Err(e) => vec![Err(e.to_string()); types.len()],
        }
        .into_iter();
        let mut out = Vec::new();
        for (d, res) in decls.iter().zip(results) {
            let name = self.type_name(&d.name.name);
            let res = res.and_then(|_| {
                let t = scoped.next().expect("a type for each result")?;
                match self.package_types.get(&name) {
                    Some(old) if *old != t => Err(Some(format!("type {} redefined", quote(&name)))),
                    _ => {
                        self.package_types.insert(name.clone(), t.clone());
                        Ok(t.type_id())
                    }
                }
            });
            if res.is_err() && !self.package_types.contains_key(&name) {
                self.failed_type_names.insert(name);
            }
            out.push(res);
        }
        out
    }

    /// Returns `typ` with each reference to a type declared in a package replaced
    /// by the type's name in the query (see [`Translator::type_name`]) except
    /// for the names in `local`, which are those of a group of type declarations
    /// being bound.  If a reference isn't to a type, reports an error and
    /// returns `None`.
    pub fn qualify_type(&mut self, typ: &ast::Type, local: &HashSet<String>) -> Option<ast::Type> {
        if !self.has_imports {
            return Some(typ.clone());
        }
        let mut ok = true;
        let out = map_type_refs(typ, &mut |r| match self.qualify_type_name(r, local) {
            Some(name) => name,
            None => {
                ok = false;
                r.name.clone()
            }
        });
        ok.then_some(out)
    }

    /// The name in the query of the type that `r` refers to.  If `r` doesn't
    /// refer to a type, reports an error and returns `None`.
    fn qualify_type_name(&mut self, r: &ast::TypeRef, local: &HashSet<String>) -> Option<String> {
        if let Some((package, member)) = r.name.split_once('.') {
            let Some(p) = self.lookup_package(package) else {
                self.error(r.loc, format!("no such type name: {}", quote(&r.name)));
                return None;
            };
            let entry = self.package_member(r.loc, &p, member)?;
            if !matches!(entry, Entry::Expr(sem::Expr::Type(_))) {
                self.error(r.loc, format!("{package}.{member} is not a type"));
                return None;
            }
            return Some(format!("{}.{member}", self.package_name(p.index?)));
        }
        if self.enclosing_package().is_none() || local.contains(&r.name) {
            return Some(r.name.clone());
        }
        let name = self.type_name(&r.name);
        if let Some(Entry::Expr(sem::Expr::Type(_))) = self.lookup_entry(&r.name) {
            return Some(name);
        }
        if self.failed_type_names.contains(&name) {
            // The declaration's error was reported.
            return Some(name);
        }
        // Don't fall back to the types of the query, which a package can't see.
        self.error(r.loc, format!("no such type name: {}", quote(&r.name)));
        None
    }
}

/// Returns `typ` with the name of each type reference in it replaced by `f`.
pub fn map_type_refs(typ: &ast::Type, f: &mut dyn FnMut(&ast::TypeRef) -> String) -> ast::Type {
    use ast::Type as T;
    super::grow(|| {
        let mut typ = typ.clone();
        let parts: Vec<&mut ast::Type> = match &mut typ {
            T::TypeRef(t) => {
                let name = f(t);
                if name != t.name {
                    Arc::make_mut(t).name = name;
                }
                vec![]
            }
            T::TypeRecord(t) => {
                let fields = &mut Arc::make_mut(t).fields;
                fields.iter_mut().map(|f| &mut f.typ).collect()
            }
            T::TypeUnion(t) => Arc::make_mut(t).types.iter_mut().collect(),
            T::TypeMap(t) => {
                let t = Arc::make_mut(t);
                vec![&mut t.key_type, &mut t.val_type]
            }
            T::TypeArray(t) => vec![&mut Arc::make_mut(t).typ],
            T::TypeSet(t) => vec![&mut Arc::make_mut(t).typ],
            T::TypeError(t) => vec![&mut Arc::make_mut(t).typ],
            T::TypeSuper(t) => vec![&mut Arc::make_mut(t).typ],
            T::TypeOption(t) => vec![&mut Arc::make_mut(t).typ],
            T::TypeTableRef(t) => vec![&mut Arc::make_mut(t).typ],
            T::TypePrimitive(_) | T::TypeEnum(_) | T::TypeDecimal(_) | T::DateTypeHack(_) => vec![],
        };
        for part in parts {
            *part = map_type_refs(part, f);
        }
        typ
    })
}
