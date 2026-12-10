package semantic

import (
	"errors"
	"fmt"
	"strings"

	"github.com/superdb/super"
	"github.com/superdb/super/compiler/ast"
	"github.com/superdb/super/compiler/parser"
	"github.com/superdb/super/compiler/semantic/sem"
)

// moduleRef is the symbol table entry for an imported module.
type moduleRef struct {
	name string
	// module is nil if the import failed.
	module *parser.Module
}

func (t *translator) importDecl(d *ast.ImportDecl) {
	m := t.ast.Module(d)
	name := d.Name
	if m != nil {
		name = m.Package.Name
	}
	if d.Alias != nil {
		name = d.Alias.Name
	}
	if m == nil {
		what := d.Name
		if d.Path != "" {
			what = d.Path
		}
		t.error(d, fmt.Errorf("cannot import %q: packages are not available here", what))
	}
	if name == "" {
		return
	}
	if name == "this" {
		t.error(d, errors.New(`cannot import a package as "this"`))
		return
	}
	if err := t.scope.BindSymbol(name, &moduleRef{name: name, module: m}); err != nil {
		t.error(d, err)
	}
	if m != nil {
		// Bind the module's declarations now so errors in them are
		// reported even if the importer doesn't use them.
		t.moduleScope(m)
	}
}

// moduleScope returns the scope of m's declarations, translating them on
// first use.  The scope has no parent so the declarations can't see the
// importer's.
func (t *translator) moduleScope(m *parser.Module) *Scope {
	if s, ok := t.modules[m]; ok {
		return s
	}
	s := NewScope(nil)
	s.module = m
	t.modules[m] = s
	save := t.scope
	t.scope = s
	t.decls(m.Decls)
	t.scope = save
	return s
}

func (s *Scope) lookupModule(name string) *moduleRef {
	if entry := s.lookupEntry(name); entry != nil {
		if ref, ok := entry.ref.(*moduleRef); ok {
			return ref
		}
	}
	return nil
}

// lookupValueModule returns the module bound to name, which is used where a
// value may appear, or nil.  In SQL, a table named name hides the module.
func (t *translator) lookupValueModule(n ast.Node, name string) *moduleRef {
	ref := t.scope.lookupModule(name)
	if ref != nil && t.isSQLTable(n, name) {
		return nil
	}
	return ref
}

// isSQLTable reports whether name is a table in the current SQL scope.
func (t *translator) isSQLTable(n ast.Node, name string) bool {
	if t.scope.sql == nil {
		return false
	}
	// An error means the name is a table but can't be used as one here,
	// which SQL resolution reports.
	e, _, err := t.scope.sql.resolveTable(n, name, nil)
	return e != nil || err != nil
}

// enclosingModule returns the module whose declarations enclose s or nil.
func (s *Scope) enclosingModule() *parser.Module {
	for ; s != nil; s = s.parent {
		if s.module != nil {
			return s.module
		}
	}
	return nil
}

// moduleMember returns the symbol table entry of the member name of the
// module of ref or, if there's no such member, reports an error and returns
// nil.
func (t *translator) moduleMember(n ast.Node, ref *moduleRef, name string) *entry {
	if ref.module == nil {
		// The import failed and was reported.
		return nil
	}
	if e, ok := t.moduleScope(ref.module).symbols[name]; ok {
		if _, ok := e.ref.(*moduleRef); !ok {
			return e
		}
	}
	t.error(n, fmt.Errorf("module %q has no member %q", ref.name, name))
	return nil
}

// moduleExpr translates the member name of the module of ref used as a value.
func (t *translator) moduleExpr(n ast.Node, ref *moduleRef, name string, inType super.Type) (sem.Expr, super.Type) {
	entry := t.moduleMember(n, ref, name)
	if entry == nil {
		return badExpr, t.checker.unknown
	}
	switch r := entry.ref.(type) {
	case *constDecl:
		e := r.resolve(t)
		return e, t.checker.expr(inType, e)
	case *queryDecl:
		seq, typ := r.resolve(t)
		return t.newSubqueryExpr(n, false, false, seq, typ)
	case *sem.TypeExpr:
		return r, super.TypeType
	case *funcDecl:
		t.error(n, fmt.Errorf("function %s.%s referenced but not called (consider &%s.%s to create a function value)", ref.name, name, ref.name, name))
	case *opDecl:
		t.error(n, fmt.Errorf("operator %s.%s used as a value", ref.name, name))
	default:
		t.error(n, fmt.Errorf("%s.%s cannot be used as a value", ref.name, name))
	}
	return badExpr, t.checker.unknown
}

// moduleOfDot returns the module bound to the LHS of a dot expression whose
// LHS is a plain identifier or nil.
func (t *translator) moduleOfDot(e ast.Expr) (*moduleRef, *ast.IDExpr) {
	dot, ok := e.(*ast.BinaryExpr)
	if !ok || dot.Op != "." {
		return nil, nil
	}
	lhs, ok := dot.LHS.(*ast.IDExpr)
	if !ok {
		return nil, nil
	}
	rhs, ok := dot.RHS.(*ast.IDExpr)
	if !ok {
		return nil, nil
	}
	if ref := t.lookupValueModule(lhs, lhs.Name); ref != nil {
		return ref, rhs
	}
	return nil, nil
}

// moduleOfCall returns the module of a call like module.func(args) or nil.
func (t *translator) moduleOfCall(call *ast.CallExpr) *moduleRef {
	if !call.Method || len(call.Args) == 0 {
		return nil
	}
	if _, ok := call.Func.(*ast.FuncNameExpr); !ok {
		return nil
	}
	if id, ok := call.Args[0].(*ast.IDExpr); ok {
		return t.lookupValueModule(id, id.Name)
	}
	return nil
}

func (t *translator) semModuleCall(call *ast.CallExpr, ref *moduleRef, inType super.Type) (sem.Expr, super.Type) {
	name := call.Func.(*ast.FuncNameExpr).Name
	entry := t.moduleMember(call.Func, ref, name)
	if entry == nil {
		return badExpr, t.checker.unknown
	}
	argExprs := call.Args[1:]
	switch r := entry.ref.(type) {
	case *funcDecl:
		args, argTypes := t.exprs(argExprs, inType)
		return t.resolver.mustResolveCall(call, r.id, args, argTypes)
	case *opDecl:
		if r.bad {
			return badExpr, t.checker.unknown
		}
		seq, typ := t.userOp(call.Loc, r, argExprs, inType)
		return t.newSubqueryExpr(call, false, false, seq, typ)
	}
	t.error(call, fmt.Errorf("%s.%s is not a function", ref.name, name))
	return badExpr, t.checker.unknown
}

func (t *translator) moduleFuncRef(f *ast.FuncNameExpr) (sem.Expr, super.Type) {
	ref := t.scope.lookupModule(f.Module)
	if ref == nil {
		t.error(f, fmt.Errorf("no such module: %q", f.Module))
		return badExpr, t.checker.unknown
	}
	entry := t.moduleMember(f, ref, f.Name)
	if entry == nil {
		return badExpr, t.checker.unknown
	}
	decl, ok := entry.ref.(*funcDecl)
	if !ok {
		t.error(f, fmt.Errorf("%s.%s is not a function", f.Module, f.Name))
		return badExpr, t.checker.unknown
	}
	return &sem.FuncRef{Node: f, ID: decl.id}, t.checker.unknown
}

// moduleOp returns the operator declaration named by call, whose Module is
// not nil, or reports an error and returns nil.
func (t *translator) moduleOp(call *ast.CallOp) *opDecl {
	module, name := call.Module.Name, call.Name.Name
	ref := t.scope.lookupModule(module)
	if ref == nil {
		t.error(call.Module, fmt.Errorf("no such module: %q", module))
		return nil
	}
	entry := t.moduleMember(call, ref, name)
	if entry == nil {
		return nil
	}
	decl, ok := entry.ref.(*opDecl)
	if !ok {
		t.error(call, fmt.Errorf("%s.%s is not an operator", module, name))
		return nil
	}
	if decl.bad {
		return nil
	}
	return decl
}

// typeName returns the name in the query of a type declared as name in the
// current scope, which for a type declared in a module is the module's
// package name, a dot, and name.
func (t *translator) typeName(name string) string {
	if m := t.scope.enclosingModule(); m != nil {
		return m.Package.Name + "." + name
	}
	return name
}

// qualifyType returns typ with each reference to a type declared in a
// module replaced by the type's name in the query (see typeName).  The
// names in local, which are those of a group of type declarations being
// bound, are mapped to their names in the query.  If a reference is to a
// module's member that isn't a type, qualifyType reports an error and
// returns false.
func (t *translator) qualifyType(typ ast.Type, local map[string]string) (ast.Type, bool) {
	ok := true
	var qualify func(ast.Type) ast.Type
	qualify = func(typ ast.Type) ast.Type {
		switch typ := typ.(type) {
		case *ast.TypeRef:
			name, valid := t.qualifyTypeName(typ, local)
			if !valid {
				ok = false
			}
			if name == "" {
				return typ
			}
			return &ast.TypeRef{Kind: typ.Kind, Name: name, Loc: typ.Loc}
		case *ast.TypeRecord:
			out := *typ
			out.Fields = make([]ast.TypeField, len(typ.Fields))
			for k, f := range typ.Fields {
				f.Type = qualify(f.Type)
				out.Fields[k] = f
			}
			return &out
		case *ast.TypeArray:
			out := *typ
			out.Type = qualify(typ.Type)
			return &out
		case *ast.TypeSet:
			out := *typ
			out.Type = qualify(typ.Type)
			return &out
		case *ast.TypeUnion:
			out := *typ
			out.Types = make([]ast.Type, len(typ.Types))
			for k, u := range typ.Types {
				out.Types[k] = qualify(u)
			}
			return &out
		case *ast.TypeMap:
			out := *typ
			out.KeyType = qualify(typ.KeyType)
			out.ValType = qualify(typ.ValType)
			return &out
		case *ast.TypeError:
			out := *typ
			out.Type = qualify(typ.Type)
			return &out
		case *ast.TypeSuper:
			out := *typ
			out.Type = qualify(typ.Type)
			return &out
		case *ast.TypeOption:
			out := *typ
			out.Type = qualify(typ.Type)
			return &out
		}
		return typ
	}
	return qualify(typ), ok
}

// qualifyTypeName returns the name in the query of the type ref refers to
// or, if ref's name is already that name, the empty string.  If ref doesn't
// refer to a type, qualifyTypeName reports an error and returns false.
func (t *translator) qualifyTypeName(ref *ast.TypeRef, local map[string]string) (string, bool) {
	if module, member, ok := strings.Cut(ref.Name, "."); ok {
		mod := t.scope.lookupModule(module)
		if mod == nil {
			if t.scope.enclosingModule() != nil {
				// A module can't see the types of modules it doesn't import.
				t.error(ref, fmt.Errorf("no such type name: %q", ref.Name))
				return "", false
			}
			return "", true
		}
		entry := t.moduleMember(ref, mod, member)
		if entry == nil {
			return "", false
		}
		if _, ok := entry.ref.(*sem.TypeExpr); !ok {
			t.error(ref, fmt.Errorf("%s.%s is not a type", module, member))
			return "", false
		}
		return t.declaredTypeName(entry), true
	}
	if t.scope.enclosingModule() == nil {
		// Outside a module, type names are those of the query.
		return "", true
	}
	if name, ok := local[ref.Name]; ok {
		return name, true
	}
	if entry := t.scope.lookupEntry(ref.Name); entry != nil {
		if _, ok := entry.ref.(*sem.TypeExpr); ok {
			return t.declaredTypeName(entry), true
		}
	}
	// Don't fall back to the types of the query, which a module can't see.
	t.error(ref, fmt.Errorf("no such type name: %q", ref.Name))
	return "", false
}

func (t *translator) declaredTypeName(entry *entry) string {
	typ, err := t.defs.LookupType(entry.ref.(*sem.TypeExpr).ID)
	if err != nil {
		panic(err)
	}
	if named, ok := typ.(*super.TypeNamed); ok {
		return named.Name
	}
	panic(typ)
}
