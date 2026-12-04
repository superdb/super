package function

import (
	"fmt"
	"net/url"
	"strconv"

	"github.com/superdb/super"
	"github.com/superdb/super/scode"
)

type ParseURI struct {
	sctx      *super.Context
	marshaler *super.Marshaler
	typ       super.Type
	builder   scode.Builder
}

func NewParseURI(sctx *super.Context) *ParseURI {
	optString := sctx.LookupTypeOption(super.TypeString)
	queryType := sctx.LookupTypeMap(super.TypeString, sctx.LookupTypeArray(super.TypeString))
	// The scheme and path are the components every URI has (the path
	// may be empty), so they're always present.  The others are
	// optional fields that are none when absent or empty.
	typ, err := sctx.LookupTypeRecord([]super.Field{
		super.NewField("scheme", super.TypeString),
		super.NewField("opaque", optString),
		super.NewField("user", optString),
		super.NewField("password", optString),
		super.NewField("host", optString),
		super.NewField("port", sctx.LookupTypeOption(super.TypeUint16)),
		super.NewField("path", super.TypeString),
		super.NewField("query", sctx.LookupTypeOption(queryType)),
		super.NewField("fragment", optString),
	})
	if err != nil {
		panic(err)
	}
	return &ParseURI{sctx: sctx, marshaler: super.NewMarshaler(sctx), typ: typ}
}

func (p *ParseURI) Call(args []super.Value) super.Value {
	in := args[0].Under()
	if in.IsNull() {
		return super.Null
	}
	if !in.IsString() {
		return p.sctx.WrapError("parse_uri: string arg required", args[0])
	}
	s := super.DecodeString(in.Bytes())
	u, err := url.Parse(s)
	if err != nil {
		return p.sctx.WrapError("parse_uri: "+err.Error(), in)
	}
	var port uint64
	portString := u.Port()
	if portString != "" {
		port, err = strconv.ParseUint(portString, 10, 16)
		if err != nil {
			return p.sctx.WrapError(fmt.Sprintf("parse_uri: invalid port %q", portString), in)
		}
	}
	b := &p.builder
	b.Reset()
	b.Append(super.EncodeString(u.Scheme))
	appendOptString(b, u.Opaque)
	appendOptString(b, u.User.Username())
	password, _ := u.User.Password()
	appendOptString(b, password)
	appendOptString(b, u.Hostname())
	if portString != "" {
		super.BuildSome(b, super.EncodeUint(port))
	} else {
		super.BuildNone(b)
	}
	b.Append(super.EncodeString(u.Path))
	if q := u.Query(); len(q) > 0 {
		val, err := p.marshaler.Marshal(q)
		if err != nil {
			panic(err)
		}
		super.BuildSome(b, val.Bytes())
	} else {
		super.BuildNone(b)
	}
	appendOptString(b, u.Fragment)
	return super.NewValue(p.typ, b.Bytes())
}

func appendOptString(b *scode.Builder, s string) {
	if s == "" {
		super.BuildNone(b)
	} else {
		super.BuildSome(b, super.EncodeString(s))
	}
}
