package dag

import (
	"encoding/json"
	"fmt"
	"slices"

	"github.com/superdb/super/order"
	"github.com/superdb/super/pkg/field"
)

type MainExpr struct {
	Types            []byte             `json:"types"`
	Funcs            []*FuncDef         `json:"funcs"`
	MaterializedDefs []*MaterializedDef `json:"materialized_defs"`
	Expr             Expr               `json:"expr"`
}

type (
	Expr interface {
		exprNode()
	}
	RecordElem interface {
		recordElemNode()
	}
	VectorElem interface {
		vectorElemNode()
	}
)

// Exprs

type (
	AggExpr struct {
		Kind     string `json:"kind" unpack:""`
		Name     string `json:"name"`
		Distinct bool   `json:"distinct"`
		Expr     Expr   `json:"expr"`
		Params   []Expr `json:"params,omitempty"` // constant parameters, e.g., q in quantile(x, q)
		Filter   Expr   `json:"filter"`
	}
	ArrayExpr struct {
		Kind  string       `json:"kind" unpack:""`
		Elems []VectorElem `json:"elems"`
	}
	// A BadExpr node is a placeholder for an expression containing semantic
	// errors.
	BadExpr struct {
		Kind string `json:"kind" unpack:""`
	}
	BinaryExpr struct {
		Kind string `json:"kind" unpack:""`
		Op   string `json:"op"`
		LHS  Expr   `json:"lhs"`
		RHS  Expr   `json:"rhs"`
	}
	CallExpr struct {
		Kind string `json:"kind" unpack:""`
		Tag  string `json:"tag"`
		Args []Expr `json:"args"`
	}
	CondExpr struct {
		Kind string `json:"kind" unpack:""`
		Cond Expr   `json:"cond"`
		Then Expr   `json:"then"`
		Else Expr   `json:"else"`
	}
	DotExpr struct {
		Kind    string `json:"kind" unpack:""`
		LHS     Expr   `json:"lhs"`
		RHS     string `json:"rhs"`
		Noneish bool   `json:"noneish"`
		Nullish bool   `json:"nullish"`
	}
	IndexExpr struct {
		Kind  string `json:"kind" unpack:""`
		Expr  Expr   `json:"expr"`
		Index Expr   `json:"index"`
		Base1 bool   `json:"base1"`
	}
	IsNullExpr struct {
		Kind string `json:"kind" unpack:""`
		Expr Expr   `json:"expr"`
	}
	TypeAssertExpr struct {
		Kind string `json:"kind" unpack:""`
		Expr Expr   `json:"expr"`
		Type Expr   `json:"type"`
	}
	// MatchExpr is a match expression.  Each case's result is evaluated on
	// the case's input and Else is evaluated on ElseInput.
	MatchExpr struct {
		Kind      string      `json:"kind" unpack:""`
		Expr      Expr        `json:"expr"`
		Cases     []MatchCase `json:"cases"`
		Else      Expr        `json:"else"`
		ElseInput Expr        `json:"else_input"`
	}
	MapCallExpr struct {
		Kind   string    `json:"kind" unpack:""`
		Expr   Expr      `json:"expr"`
		Lambda *CallExpr `json:"lambda"`
	}
	MapExpr struct {
		Kind    string  `json:"kind" unpack:""`
		Entries []Entry `json:"entries"`
	}
	PrimitiveExpr struct {
		Kind  string `json:"kind" unpack:""`
		Value string `json:"value"`
	}
	RecordExpr struct {
		Kind  string       `json:"kind" unpack:""`
		Elems []RecordElem `json:"elems"`
	}
	RegexpMatchExpr struct {
		Kind    string `json:"kind" unpack:""`
		Pattern string `json:"pattern"`
		Expr    Expr   `json:"expr"`
	}
	RegexpSearchExpr struct {
		Kind    string `json:"kind" unpack:""`
		Pattern string `json:"pattern"`
		Expr    Expr   `json:"expr"`
	}
	SearchExpr struct {
		Kind  string `json:"kind" unpack:""`
		Text  string `json:"text"`
		Value string `json:"value"`
		Expr  Expr   `json:"expr"`
	}
	SetExpr struct {
		Kind  string       `json:"kind" unpack:""`
		Elems []VectorElem `json:"elems"`
	}
	SliceExpr struct {
		Kind  string `json:"kind" unpack:""`
		Expr  Expr   `json:"expr"`
		From  Expr   `json:"from"`
		To    Expr   `json:"to"`
		Base1 bool   `json:"base1"`
	}
	SortExpr struct {
		Key   Expr        `json:"key"`
		Order order.Which `json:"order"`
		Nulls order.Nulls `json:"nulls"`
	}
	// StringMatchExpr is true for strings that equal Literal or have it as
	// a prefix, as a suffix, or anywhere, as Op ("equal", "prefix",
	// "suffix", or "contains") says, and a type mismatch for values that
	// aren't strings.  The optimizer creates it from a simple
	// RegexpMatchExpr.
	StringMatchExpr struct {
		Kind    string `json:"kind" unpack:""`
		Op      string `json:"op"`
		Literal string `json:"literal"`
		Expr    Expr   `json:"expr"`
	}
	SubqueryExpr struct {
		Kind         string `json:"kind" unpack:""`
		Materialized bool   `json:"materialized"`
		// SQL is true for a subquery in a SQL expression, whose value is
		// null when the subquery produces no values.  Otherwise, the value
		// is none.
		SQL  bool `json:"sql,omitempty"`
		Body Seq  `json:"body"`
	}
	ThisExpr struct {
		Kind  string      `json:"kind" unpack:""`
		Chain field.Chain `json:"chain"`
	}
	TypeExpr struct {
		Kind string `json:"kind" unpack:""`
		ID   int    `json:"id"`
	}
	UnaryExpr struct {
		Kind    string `json:"kind" unpack:""`
		Op      string `json:"op"`
		Operand Expr   `json:"operand"`
	}
)

type MatchCase struct {
	Type  Expr `json:"type"`
	Input Expr `json:"input"`
	Expr  Expr `json:"expr"`
}

func (*AggExpr) exprNode()          {}
func (*ArrayExpr) exprNode()        {}
func (*BadExpr) exprNode()          {}
func (*BinaryExpr) exprNode()       {}
func (*CallExpr) exprNode()         {}
func (*CondExpr) exprNode()         {}
func (*DotExpr) exprNode()          {}
func (*IndexExpr) exprNode()        {}
func (*IsNullExpr) exprNode()       {}
func (*TypeAssertExpr) exprNode()   {}
func (*MatchExpr) exprNode()        {}
func (*MapCallExpr) exprNode()      {}
func (*MapExpr) exprNode()          {}
func (*PrimitiveExpr) exprNode()    {}
func (*RecordExpr) exprNode()       {}
func (*RegexpMatchExpr) exprNode()  {}
func (*RegexpSearchExpr) exprNode() {}
func (*SearchExpr) exprNode()       {}
func (*SetExpr) exprNode()          {}
func (*SliceExpr) exprNode()        {}
func (*StringMatchExpr) exprNode()  {}
func (*SubqueryExpr) exprNode()     {}
func (*ThisExpr) exprNode()         {}
func (*TypeExpr) exprNode()         {}
func (*UnaryExpr) exprNode()        {}

// Various Expr fields.

type (
	Entry struct {
		Key   Expr `json:"key"`
		Value Expr `json:"value"`
	}
	Field struct {
		Kind  string `json:"kind" unpack:""`
		Name  string `json:"name"`
		Value Expr   `json:"value"`
	}
	Spread struct {
		Kind string `json:"kind" unpack:""`
		Expr Expr   `json:"expr"`
	}
	VectorValue struct {
		Kind string `json:"kind" unpack:""`
		Expr Expr   `json:"expr"`
	}
)

func (*Field) recordElemNode()       {}
func (*Spread) recordElemNode()      {}
func (*Spread) vectorElemNode()      {}
func (*VectorValue) vectorElemNode() {}

func NewBinaryExpr(op string, lhs, rhs Expr) *BinaryExpr {
	return &BinaryExpr{
		Kind: "BinaryExpr",
		Op:   op,
		LHS:  lhs,
		RHS:  rhs,
	}
}

func NewCall(tag string, args []Expr) *CallExpr {
	return &CallExpr{
		Kind: "CallExpr",
		Tag:  tag,
		Args: args,
	}
}

func NewThis(chain field.Chain) *ThisExpr {
	return &ThisExpr{"ThisExpr", chain}
}

func (t *ThisExpr) String() string {
	return t.Chain.String()
}

func NewUnaryExpr(op string, e Expr) *UnaryExpr {
	return &UnaryExpr{"UnaryExpr", op, e}
}

func CopyExpr(e Expr) Expr {
	if e == nil {
		panic("CopyExpr nil")
	}
	b, err := json.Marshal(e)
	if err != nil {
		panic(err)
	}
	var copy Expr
	if err := unpacker.Unmarshal(b, &copy); err != nil {
		panic(err)
	}
	return copy
}

// NewRecordExprFromAssignments returns a record expression whose fields are
// the static LHS paths of assignments, nested as needed, and whose values are
// the corresponding RHS expressions.
func NewRecordExprFromAssignments(assignments []Assignment) (*RecordExpr, error) {
	rec := &RecordExpr{Kind: "RecordExpr"}
	for _, a := range assignments {
		lhs, ok := a.LHS.(*ThisExpr)
		if !ok {
			return nil, fmt.Errorf("dynamic field name not supported: %#v", a.LHS)
		}
		addChainToRecordExpr(rec, lhs.Chain, a.RHS)
	}
	return rec, nil
}

func addChainToRecordExpr(rec *RecordExpr, chain field.Chain, expr Expr) {
	if len(chain) == 1 {
		rec.Elems = append(rec.Elems, &Field{Kind: "Field", Name: chain[0].ID, Value: expr})
		return
	}
	i := slices.IndexFunc(rec.Elems, func(elem RecordElem) bool {
		f, ok := elem.(*Field)
		return ok && f.Name == chain[0].ID
	})
	if i == -1 {
		i = len(rec.Elems)
		rec.Elems = append(rec.Elems, &Field{Kind: "Field", Name: chain[0].ID, Value: &RecordExpr{Kind: "RecordExpr"}})
	}
	addChainToRecordExpr(rec.Elems[i].(*Field).Value.(*RecordExpr), chain[1:], expr)
}

// IsConst returns true if e is a literal or a record, array, set, or map
// expression built entirely from literals.
func IsConst(e Expr) bool {
	switch e := e.(type) {
	case *PrimitiveExpr:
		return true
	case *RecordExpr:
		for _, elem := range e.Elems {
			if field, ok := elem.(*Field); !ok || !IsConst(field.Value) {
				return false
			}
		}
		return true
	case *ArrayExpr:
		return isConstVectorElems(e.Elems)
	case *SetExpr:
		return isConstVectorElems(e.Elems)
	case *MapExpr:
		for _, entry := range e.Entries {
			if !IsConst(entry.Key) || !IsConst(entry.Value) {
				return false
			}
		}
		return true
	default:
		return false
	}
}

func isConstVectorElems(elems []VectorElem) bool {
	for _, elem := range elems {
		if val, ok := elem.(*VectorValue); !ok || !IsConst(val.Expr) {
			return false
		}
	}
	return true
}
