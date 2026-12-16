package semantic

import (
	"context"
	"errors"
	"reflect"
	"slices"
	"strings"
	"uuid"

	"github.com/superdb/super"
	"github.com/superdb/super/compiler/ast"
	"github.com/superdb/super/compiler/dag"
	"github.com/superdb/super/compiler/parser"
	"github.com/superdb/super/compiler/semantic/sem"
	"github.com/superdb/super/compiler/srcfiles"
	"github.com/superdb/super/runtime/exec"
	"github.com/superdb/super/sup"
)

// Analyze performs a semantic analysis of the AST, translating it from AST
// to DAG form, resolving syntax ambiguities, and performing constant propagation.
// After semantic analysis, the DAG is ready for either optimization or compilation.
func Analyze(ctx context.Context, p *parser.AST, env *exec.Environment, extInput bool) (*dag.Main, error) {
	if extInput {
		p.PrependFileScan([]string{"stdio:stdin"})
	}
	t := newTranslator(ctx, reporter{p.Files()}, env)
	t.checker.pushErrs()
	seq, _ := t.seq(p.Parsed(), super.TypeNull)
	errs := t.checker.popErrs()
	errs.flushErrs(t.reporter)
	if err := t.Error(); err != nil {
		return nil, err
	}
	if !HasSource(seq) {
		if t.env.IsAttached() {
			if len(seq) == 0 {
				return nil, errors.New("query text is missing")
			}
			seq.Prepend(&sem.NullScan{})
		} else {
			// This is a local query and there's no external input
			// (i.e., no command-line file args)
			seq.Prepend(&sem.NullScan{})
		}
	}
	t.undoSemiJoins()
	main := newDagen(t.reporter).assemble(seq, t.getTypes(), t.resolver.funcs, t.materializedDefs)
	if env.FuseInput {
		dag.WalkT(reflect.ValueOf(main), fuseInput)
	}
	return main, t.Error()
}

func fuseInput(seq dag.Seq) dag.Seq {
	for i := 0; i < len(seq); i++ {
		switch seq[i].(type) {
		case *dag.FileScan, *dag.HTTPScan, *dag.TableScan, *dag.RobotScan:
			f := &dag.FuseOp{Kind: "FuseOp", Complete: true}
			seq = slices.Insert(seq, i+1, dag.Op(f))
		}
	}
	return seq
}

// Translate AST into semantic tree.  Resolve all bindings
// between symbols and their entities and flatten all scopes
// creating a global function table.  Convert SQL entities
// to dataflow.
type translator struct {
	reporter
	ctx              context.Context
	resolver         *resolver
	checker          *checker
	opCnt            map[*ast.OpDecl]int
	opStack          []string
	cteStack         []*sqlCTE
	env              *exec.Environment
	scope            *Scope
	sctx             *super.Context
	types            *sup.Analyzer
	defs             *super.Context
	materializedDefs []*materializedDef // indexed by sem.MaterializedScan.Tag
	// aggArgType, when not nil, is the type of the input to the arguments
	// of aggregate functions, which differs from the type an aggregate
	// output is otherwise checked against (see the aggregate operator).
	aggArgType super.Type
	// derefTypes holds the type of the argument of each deref and resolve
	// call for the semi-join rewrite (see semiJoin).
	derefTypes map[*sem.CallExpr]super.Type
	// semiJoins are the semi-joins of semiJoin, which are undone for a
	// table that the query puts rows into (see undoSemiJoins).
	semiJoins []semiJoinRec
	// putTables are the tables that the query puts rows into.
	putTables map[uuid.UUID]bool
}

type materializedDef struct {
	name string
	body sem.Seq
	typ  super.Type
	// subquery is non-nil for a definition hoisted from a subquery
	// expression (see translator.subqueryMaterializedScan).
	subquery *subqueryKey
}

type subqueryKey struct {
	// node is the subquery's AST node if it's explicitly materialized and
	// nil otherwise.
	node ast.Node
}

func newTranslator(ctx context.Context, r reporter, env *exec.Environment) *translator {
	defs := super.NewContext()
	t := &translator{
		reporter: r,
		ctx:      ctx,
		opCnt:    make(map[*ast.OpDecl]int),
		env:      env,
		scope:    NewScope(nil),
		sctx:     super.NewContext(),
		// We make a SUP analyzer to translate ast.Type entities in SuperSQL type decls
		// to the named type in the defs context.  This context will hold only the
		// types referred to by TypeRefs in the resulting sem tree.  This provides the
		// means to create dag.TypeRef references these types and serialize the defs tyepdefs
		// table into the DAG header.
		types: sup.NewAnalyzer(defs),
		defs:  defs,
	}
	t.checker = newChecker(t)
	t.resolver = newResolver(t)
	return t
}

func HasSource(seq sem.Seq) bool {
	if len(seq) == 0 {
		return false
	}
	switch op := seq[0].(type) {
	case *sem.FileScan, *sem.HTTPScan, *sem.TableScan, *sem.DBMetaScan, *sem.TableMetaScan, *sem.CommitMetaScan, *sem.DeleteScan, *sem.MaterializedScan, *sem.NullScan:
		return true
	case *sem.ForkOp:
		for _, path := range op.Paths {
			if !HasSource(path) {
				return false
			}
		}
		return true
	}
	return false
}

func (t *translator) Error() error {
	return t.reporter.Error()
}

func (t *translator) enterScope() {
	t.scope = NewScope(t.scope)
}

func (t *translator) exitScope() {
	t.scope = t.scope.parent
}

func (t *translator) getTypes() []byte {
	return t.defs.TypeDefs().Bytes()
}

type opDecl struct {
	ast   *ast.OpDecl
	scope *Scope // parent scope of op declaration.
	bad   bool
}

type opCycleError []string

func (e opCycleError) Error() string {
	var b strings.Builder
	b.WriteString("operator cycle found: ")
	for i, op := range e {
		if i > 0 {
			b.WriteString(" -> ")
		}
		b.WriteString(op)
	}
	return b.String()
}

var (
	badExpr  = &sem.BadExpr{}
	badOp    = &sem.BadOp{}
	badTable = &staticTable{}
	badType  = &super.TypeOfNull{}
)

type reporter struct {
	*srcfiles.List
}

func (r reporter) error(n ast.Node, err error) {
	r.AddError(err.Error(), n.Pos(), n.End())
}

func isURL(s string) bool {
	return strings.HasPrefix(s, "http://") || strings.HasPrefix(s, "https://")
}
