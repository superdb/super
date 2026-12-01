package vio

import (
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/vector"
)

type Pushdown interface {
	Projection() field.Projection
	SearchFilter() (SearchEvaluator, error)
	MetaFilter() (*Filter, error)
	DataFilter() (*Filter, error)
	Unordered() bool
}

type Evaluator interface {
	Eval(vector.Any) vector.Any
}

type SearchEvaluator interface {
	Eval(bufs []string) bool
}

type Filter struct {
	Expr       Evaluator
	Projection field.Projection
}
