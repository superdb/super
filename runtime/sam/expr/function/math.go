package function

import (
	"math"

	"github.com/superdb/super"
	"github.com/superdb/super/pkg/anymath"
	"github.com/superdb/super/runtime/sam/expr"
	"github.com/superdb/super/runtime/sam/expr/coerce"
)

type reducer struct {
	sctx *super.Context
	name string
	fn   *anymath.Function
}

func NewReducer(sctx *super.Context, name string, fn *anymath.Function) expr.Function {
	return &reducer{sctx, name, fn}
}

func (r *reducer) Call(args []super.Value) super.Value {
	args = underAll(args)
	for _, val := range args {
		if val.IsNull() {
			return super.Null
		}
	}
	for _, val := range args {
		if val.IsError() {
			return val
		}
	}
	// If all arguments have the same underlying type, so does the result.
	// Otherwise, it's float64 if any argument is a float, int64 if any is
	// signed, and uint64 if all are unsigned.
	typ := args[0].Type()
	var float, signed bool
	for _, val := range args {
		id := val.Type().ID()
		if !super.IsNumber(id) {
			return r.errNotNumber(val)
		}
		if val.Type() != typ {
			typ = nil
		}
		float = float || super.IsFloat(id)
		signed = signed || super.IsSigned(id)
	}
	switch {
	case float:
		if typ == nil {
			typ = super.TypeFloat64
		}
		result := toFloat64(args[0])
		for _, val := range args[1:] {
			result = r.fn.Float64(result, toFloat64(val))
		}
		return super.NewFloat(typ, result)
	case signed:
		if typ == nil {
			typ = super.TypeInt64
		}
		result := r.fn.Init.Int64
		for _, val := range args {
			v, ok := toInt64(val)
			if !ok {
				return r.sctx.WrapError(r.name+": "+coerce.ErrOverflow.Error(), val)
			}
			result = r.fn.Int64(result, v)
		}
		return super.NewInt(typ, result)
	default:
		if typ == nil {
			typ = super.TypeUint64
		}
		result := args[0].Uint()
		for _, val := range args[1:] {
			result = r.fn.Uint64(result, val.Uint())
		}
		return super.NewUint(typ, result)
	}
}

func toFloat64(val super.Value) float64 {
	switch id := val.Type().ID(); {
	case super.IsFloat(id):
		return val.Float()
	case super.IsSigned(id):
		return float64(val.Int())
	}
	return float64(val.Uint())
}

func toInt64(val super.Value) (int64, bool) {
	if super.IsUnsigned(val.Type().ID()) {
		u := val.Uint()
		return int64(u), u <= math.MaxInt64
	}
	return val.Int(), true
}

func (r *reducer) errNotNumber(val super.Value) super.Value {
	return r.sctx.WrapError(r.name+": not a number", val)
}
