package rungen

import (
	"slices"

	"github.com/superdb/super"
	"github.com/superdb/super/compiler/dag"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/vector/vio"
)

type pushdown struct {
	projection   field.Projection
	metaFilter   *dagFilter
	searchFilter *dagFilter
	dataFilter   *dagFilter
	unordered    bool
	builder      *Builder
}

type dagFilter struct {
	projection field.Projection
	expr       dag.Expr
}

var _ vio.Pushdown = (*pushdown)(nil)

// The filter methods compile a fresh evaluator for each call since scanners
// may cache state in them.  Scanners may call them concurrently at run time
// so they lock the builder.

func (p *pushdown) DataFilter() (*vio.Filter, error) {
	if p.dataFilter == nil {
		return nil, nil
	}
	p.builder.mu.Lock()
	defer p.builder.mu.Unlock()
	e, err := p.builder.compileVamExpr(p.dataFilter.expr)
	if err != nil {
		return nil, err
	}
	return &vio.Filter{Expr: e, Projection: p.dataFilter.projection}, nil
}

func (p *pushdown) SearchFilter() (vio.SearchEvaluator, error) {
	if p.searchFilter == nil {
		return nil, nil
	}
	p.builder.mu.Lock()
	defer p.builder.mu.Unlock()
	return CompileSearch(p.builder.sctx(), p.searchFilter.expr)
}

func (p *pushdown) MetaFilter() (*vio.Filter, error) {
	if p.metaFilter == nil {
		return nil, nil
	}
	p.builder.mu.Lock()
	defer p.builder.mu.Unlock()
	e, err := p.builder.compileVamExpr(p.metaFilter.expr)
	if err != nil {
		return nil, err
	}
	return &vio.Filter{Expr: e, Projection: p.metaFilter.projection}, nil
}

func (p *pushdown) Projection() field.Projection {
	return p.projection
}

func (p *pushdown) Unordered() bool {
	return p.unordered
}

// compilePushdown returns the vio.Pushdown for p.
func (b *Builder) compilePushdown(p *dag.Pushdown) (*pushdown, error) {
	var metaFilter *dagFilter
	if mf := p.MetaFilter; mf != nil {
		metaFilter = &dagFilter{field.NewProjectionMaybe(mf.HasProjection, mf.Projection, mf.TypeProjection, mf.ShallowTypeProjection, nil), mf.Expr}
	}
	var dataFilter *dagFilter
	if df := p.DataFilter; df != nil {
		dataFilter = &dagFilter{field.NewProjectionMaybe(df.HasProjection, df.Projection, df.TypeProjection, df.ShallowTypeProjection, nil), df.Expr}
	}
	var searchFilter *dagFilter
	if sf := p.SearchFilter; sf != nil {
		searchFilter = &dagFilter{nil, sf.Expr}
	}
	asserts, err := b.resolveAsserts(p.AssertProjection)
	if err != nil {
		return nil, err
	}
	projection := field.NewProjectionMaybe(p.HasProjection, p.Projection, p.TypeProjection, p.ShallowTypeProjection, asserts)
	return b.newPushdown(projection, metaFilter, searchFilter, dataFilter, p.Unordered), nil
}

// resolveAsserts returns the Projection for asserts with the DAG type ID of
// each assertion replaced with the ID of the type in the query's type context
// (see field.ProjectionNode).
func (b *Builder) resolveAsserts(asserts []field.AssertPath) (field.Projection, error) {
	resolved := slices.Clone(asserts)
	for i, a := range resolved {
		typ, err := b.lookupType(a.TypeID)
		if err != nil {
			return nil, err
		}
		resolved[i].TypeID = super.TypeID(typ)
	}
	return field.UnflattenAsserts(resolved), nil
}
