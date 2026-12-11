package vbuild

import (
	"net/netip"
	"uuid"

	"github.com/superdb/super"
	"github.com/superdb/super/vector"
)

type Builder interface {
	Write(vector.Any)
	Build() vector.Any
}

func New(typ super.Type) Builder {
	switch typ := typ.(type) {
	case *super.TypeOfUint8,
		*super.TypeOfUint16,
		*super.TypeOfUint32,
		*super.TypeOfUint64:
		return &genericBuilder[uint64]{
			valuesOf: func(vec vector.Any) []uint64 { return vec.(*vector.Uint).Values },
			build: func(vals []uint64) vector.Any {
				return vector.NewUint(typ, vals)
			},
		}
	case *super.TypeOfInt8,
		*super.TypeOfInt16,
		*super.TypeOfInt32,
		*super.TypeOfInt64,
		*super.TypeOfDuration,
		*super.TypeOfTimestamp:
		return &genericBuilder[int64]{
			valuesOf: func(vec vector.Any) []int64 { return vec.(*vector.Int).Values },
			build: func(vals []int64) vector.Any {
				return vector.NewInt(typ, vals)
			},
		}
	case *super.TypeOfFloat16,
		*super.TypeOfFloat32,
		*super.TypeOfFloat64:
		return &genericBuilder[float64]{
			valuesOf: func(vec vector.Any) []float64 { return vec.(*vector.Float).Values },
			build: func(vals []float64) vector.Any {
				return vector.NewFloat(typ, vals)
			},
		}
	case *super.TypeOfBool:
		return &boolBuilder{}
	case *super.TypeOfString,
		*super.TypeOfBytes:
		return newBytesBuilder(typ)
	case *super.TypeOfUUID:
		return &genericBuilder[uuid.UUID]{
			valuesOf: func(vec vector.Any) []uuid.UUID { return vec.(*vector.UUID).Values },
			build: func(vals []uuid.UUID) vector.Any {
				return vector.NewUUID(vals)
			},
		}
	case *super.TypeOfIP:
		return &genericBuilder[netip.Addr]{
			valuesOf: func(vec vector.Any) []netip.Addr { return vec.(*vector.IP).Values },
			build: func(vals []netip.Addr) vector.Any {
				return vector.NewIP(vals)
			},
		}
	case *super.TypeOfNet:
		return &genericBuilder[netip.Prefix]{
			valuesOf: func(vec vector.Any) []netip.Prefix { return vec.(*vector.Net).Values },
			build: func(vals []netip.Prefix) vector.Any {
				return vector.NewNet(vals)
			},
		}
	case *super.TypeOfType:
		// Type values are built as type IDs in the context of the vectors
		// written.
		var sctx *super.Context
		return &genericBuilder[uint32]{
			valuesOf: func(vec vector.Any) []uint32 {
				tv := vec.(*vector.TypeValue)
				sctx = tv.Sctx()
				return tv.IDs()
			},
			build: func(vals []uint32) vector.Any {
				return vector.NewTypeValueFromIDs(sctx, vals)
			},
		}
	case *super.TypeOfNull:
		return &nullBuilder{}
	case *super.TypeOfMissing:
		return &missingBuilder{}
	case *super.TypeOfNone:
		return &noneBuilder{}
	case *super.TypeOfUnimplemented, *super.TypeDecimal:
		// Vectors of these types are always empty as values are
		// represented as errors (see super.Context.NewUnimplemented).
		return &emptyBuilder{typ}
	case *super.TypeRecord:
		return newRecordBuilder(typ)
	case *super.TypeArray, *super.TypeSet:
		return newArraySetBuilder(typ)
	case *super.TypeMap:
		return newMapBuilder(typ)
	case *super.TypeUnion:
		return newUnionBuilder(typ)
	case *super.TypeEnum:
		return newEnumBuilder(typ)
	case *super.TypeError:
		return &errorBuilder{typ: typ, vals: New(typ.Type)}
	case *super.TypeNamed:
		return newNamedBuilder(typ)
	case *super.TypeRef:
		return newRefBuilder(typ)
	case *super.TypeSuper:
		if super.IsSuperAll(typ) {
			return newAnyBuilder(typ)
		}
		return newSuperBuilder(typ)
	case *super.TypeOption:
		return newOptionBuilder(typ)
	default:
		panic(typ)
	}
}
