package function

import (
	"encoding/binary"

	"github.com/superdb/super"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/vector"
	"github.com/zeebo/blake3"
)

// HashLen is the length in bytes of a value's hash.
const HashLen = 16

// Hash computes a content hash of a value: the BLAKE3 hash, truncated to
// HashLen bytes, of a canonical serialization of the value's type and the
// value's bytes.  The type is serialized as a type value (see
// super.EncodeTypeValue), which describes the type by its structure (with the
// names of named types and record fields) rather than by context-local IDs,
// so a value hashes the same in any query, process, or file.  The value's
// type is part of its hash, so values of different types hash differently
// (e.g., 1 and 1::int32, or {a:1,b:2} and {b:2,a:1}).  An argument is defused
// and taken out of its union before it's hashed (as for any function), so a
// value hashes the same whether or not it's a super value or in a union.  The
// hash of a hash is computed like any other bytes value.
//
// Hashing super values without defusing them first would save little:
// interning 1.57M LLM trace messages, defusing took 3% of the time, while
// serializing each value (ValueAt) took 11% and BLAKE3 7%.  A faster hash
// would instead write a value's serialization to the hasher as it walks the
// value's vectors, without building the value's bytes.
type Hash struct {
	sctx   *super.Context
	hasher *blake3.Hasher
}

func NewHash(sctx *super.Context) *Hash {
	return &Hash{sctx: sctx, hasher: blake3.New()}
}

func (h *Hash) Call(args ...vector.Any) vector.Any {
	vec := args[0]
	switch vec.Kind() {
	case vector.KindError:
		return vec
	case vector.KindMissing:
		return vector.NewStringError(h.sctx, "hash: missing value", vec.Len())
	}
	tv := super.EncodeTypeValue(vec.Type())
	prefix := binary.AppendUvarint(nil, uint64(len(tv)))
	prefix = append(prefix, tv...)
	n := vec.Len()
	out := vector.NewBytesEmpty(n)
	var b scode.Builder
	var sum [32]byte
	for slot := range n {
		val := vector.ValueAt(&b, vec, slot)
		h.hasher.Reset()
		h.hasher.Write(prefix)
		h.hasher.Write(val.Bytes())
		h.hasher.Sum(sum[:0])
		out.Append(sum[:HashLen])
	}
	return out
}
