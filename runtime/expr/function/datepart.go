package function

import (
	"strings"

	"github.com/superdb/super"
	"github.com/superdb/super/runtime/expr"
	samfunc "github.com/superdb/super/runtime/sam/expr/function"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/vector"
)

//go:generate go run gendatepartfuncs.go

type DatePart struct {
	sctx *super.Context
}

func (d *DatePart) Call(args ...vector.Any) vector.Any {
	if vec, ok := expr.CatchFirst(d.sctx, expr.CatchAll, args, "date_part"); ok {
		return vec
	}
	if args[0].Type().ID() != super.IDString {
		return vector.NewWrappedError(d.sctx, "date_part: string value required for part argument", args[0])
	}
	if args[1].Type().ID() != super.IDTimestamp {
		return vector.NewWrappedError(d.sctx, "date_part: timestamp value required for time argument", args[1])
	}
	partArg, timeArg := vector.Under(args[0]), vector.Under(args[1])
	if _, ok := partArg.(*vector.Const); !ok {
		return d.slow(partArg, timeArg)
	}
	fn := datePartFuncs[strings.ToLower(vector.StringValue(partArg, 0))]
	if fn == nil {
		return vector.NewWrappedError(d.sctx, "date_part: unknown part name", args[0])
	}
	return fn(timeArg)
}

func (d *DatePart) slow(partArg, timeArg vector.Any) vector.Any {
	fn := samfunc.NewDatePart(d.sctx)
	var b scode.Builder
	vb := vector.NewDynamicValueBuilder()
	for i := range partArg.Len() {
		b.Reset()
		partArg.Serialize(&b, i)
		partVal := super.NewValue(super.TypeString, b.Bytes().Body())
		b.Reset()
		timeArg.Serialize(&b, i)
		timeVal := super.NewValue(super.TypeTimestamp, b.Bytes().Body())
		vb.Write(fn.Call([]super.Value{partVal, timeVal}))
	}
	return vb.Build(d.sctx)
}
