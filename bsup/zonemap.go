package bsup

import (
	"slices"
	"strings"
	"unicode/utf8"

	"github.com/superdb/super"
	"github.com/superdb/super/order"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/runtime/sam/expr"
	"github.com/superdb/super/vector"
)

type CollectStatsFunc func(path field.Path, min, max super.Value)

// The zone maps section of a super footer is a column frame holding a zone
// map record for each column frame of the super frame, in order.  A frame's
// zone map record is
//
//	{offset:uint64,min:<mins>,max:<maxs>}
//
// where offset is the offset of the frame from the start of its super frame
// and <mins> and <maxs> hold the minimum and maximum values of the frame's
// columns at their paths, e.g., the zone map of the column at path x.y is
// min.x.y and max.x.y.  Since the minimums and maximums are at the paths of
// the frame's values below min and max, field names in the data can't collide
// with the names of the zone map record.  A path not in a frame is missing
// from its zone map record.
//
// A path that is a column in some frame and a record in the same or another
// frame (e.g., a union of an integer and a record) can't hold both, so the
// column's zone map is kept and the zone maps of the record's columns are
// dropped in every frame.  A predicate on a path below the column then
// evaluates to an error rather than false, so the frame isn't skipped.
const (
	ZoneMapOffset = "offset"
	ZoneMapMin    = "min"
	ZoneMapMax    = "max"
)

// ZoneMapBuilder builds the zone map records of the frames of a super frame
// as a vector, column by column.  The column stats of a frame are passed to
// Collect (a CollectStatsFunc) and the frame is ended with EndFrame.
//
// Collect merges the stats of the current frame into a tree of its paths.
// EndFrame appends the minimum and maximum of each column in the tree to the
// builders of its path, whose index is in lut, and marks the frame present
// in the path's RLE.  Build nests the paths' vectors into records (with
// vector.RecordBuilder), with missing values in the frames in which a path
// isn't present, so no type fusion is needed.
type ZoneMapBuilder struct {
	cmp     expr.CompareFn
	offsets []uint64
	frame   *frameNode
	// lut maps a path (see pathKey) to its index in paths, rles, mins,
	// and maxs.
	lut   map[string]int
	paths []field.Path
	rles  []vector.RLE
	mins  []*vector.DynamicValueBuilder
	maxs  []*vector.DynamicValueBuilder
}

// frameNode is a node of the tree of the paths of the current frame, which
// is a column if min and max are valid and otherwise a record.
type frameNode struct {
	min, max super.Value
	children map[string]*frameNode
}

func NewZoneMapBuilder() *ZoneMapBuilder {
	return &ZoneMapBuilder{
		cmp: expr.NewValueCompareFn(order.Asc, order.NullsLast),
		lut: make(map[string]int),
	}
}

// Len returns the number of frames ended.
func (z *ZoneMapBuilder) Len() int {
	return len(z.offsets)
}

// Collect adds the minimum and maximum of a column of the current frame at
// path.  A frame may have more than one column at a path (e.g., for the types
// of a union), whose stats are merged.
func (z *ZoneMapBuilder) Collect(path field.Path, min, max super.Value) {
	if z.frame == nil {
		z.frame = &frameNode{}
	}
	n := z.frame
	for _, name := range path {
		child, ok := n.children[name]
		if !ok {
			if n.children == nil {
				n.children = make(map[string]*frameNode)
			}
			child = &frameNode{}
			n.children[name] = child
		}
		n = child
	}
	if !n.min.IsValid() {
		n.min, n.max = min, max
		return
	}
	if z.cmp(min, n.min) < 0 {
		n.min = min
	}
	if z.cmp(max, n.max) > 0 {
		n.max = max
	}
}

// EndFrame ends the current frame, whose offset from the start of its super
// frame is offset.
func (z *ZoneMapBuilder) EndFrame(offset uint64) {
	if z.frame != nil {
		z.endNode(z.frame, nil, uint32(len(z.offsets)))
		z.frame = nil
	}
	z.offsets = append(z.offsets, offset)
}

// endNode appends the stats of the columns at and below n, which is at path,
// to the builders of their paths.  A column's stats are appended and the
// stats below it are dropped (see ZoneMapOffset).
func (z *ZoneMapBuilder) endNode(n *frameNode, path field.Path, frame uint32) {
	if n.min.IsValid() {
		i := z.lookup(path)
		z.mins[i].Write(truncateMin(n.min))
		z.maxs[i].Write(truncateMax(n.max))
		z.rles[i].Touch(frame)
		return
	}
	for name, child := range n.children {
		z.endNode(child, append(path, name), frame)
	}
}

// lookup returns the index of path, adding it if it's new.
func (z *ZoneMapBuilder) lookup(path field.Path) int {
	key := strings.Join(path, "\x00")
	i, ok := z.lut[key]
	if !ok {
		i = len(z.paths)
		z.lut[key] = i
		z.paths = append(z.paths, slices.Clone(path))
		z.rles = append(z.rles, vector.RLE{})
		z.mins = append(z.mins, vector.NewDynamicValueBuilder())
		z.maxs = append(z.maxs, vector.NewDynamicValueBuilder())
	}
	return i
}

// Build returns the vector of the zone map records of the frames ended.  The
// paths below a column are dropped (see ZoneMapOffset).
func (z *ZoneMapBuilder) Build(sctx *super.Context) *vector.Record {
	n := uint32(len(z.offsets))
	offsets := vector.NewUint(super.TypeUint64, z.offsets)
	var mins, maxs vector.Any
	if len(z.paths) == 0 {
		mins, maxs = vector.NewMissing(n), vector.NewMissing(n)
	} else {
		// Sorting puts each path before the paths below it, which are
		// skipped, and orders the fields of the records.
		index := make([]int, len(z.paths))
		for i := range index {
			index[i] = i
		}
		slices.SortFunc(index, func(a, b int) int {
			return z.paths[a].Compare(z.paths[b])
		})
		var paths field.List
		var minVecs, maxVecs []vector.Any
		for _, i := range index {
			if len(paths) > 0 && z.paths[i].HasStrictPrefix(paths[len(paths)-1]) {
				// The path is below a column (it's a record in some
				// other frame) and a field can't be both, so drop it.
				continue
			}
			absent := z.rles[i].End(n)
			paths = append(paths, z.paths[i])
			minVecs = append(minVecs, column(sctx, z.mins[i], n, absent))
			maxVecs = append(maxVecs, column(sctx, z.maxs[i], n, absent))
		}
		if len(paths[0]) == 0 {
			// The values of the frames aren't records so the empty path is
			// the only column.
			mins, maxs = minVecs[0], maxVecs[0]
		} else {
			b, err := vector.NewRecordBuilder(sctx, paths)
			if err != nil {
				panic(err)
			}
			mins, maxs = b.New(minVecs), b.New(maxVecs)
		}
	}
	typ := sctx.MustLookupTypeRecord([]super.Field{
		super.NewField(ZoneMapOffset, offsets.Type()),
		super.NewField(ZoneMapMin, mins.Type()),
		super.NewField(ZoneMapMax, maxs.Type()),
	})
	return vector.NewRecord(typ, []vector.Any{offsets, mins, maxs}, n)
}

// column returns the vector of the n frames of the values in b, which are
// missing in the frames whose run lengths are in absent (see vector.RLE).
func column(sctx *super.Context, b *vector.DynamicValueBuilder, n uint32, absent []uint32) vector.Any {
	vec := b.Build(sctx)
	if d, ok := vec.(*vector.Dynamic); ok {
		vec = vector.NewUnionFromDynamic(sctx, d)
	}
	if absent == nil {
		return vec
	}
	return vector.NewUnionNoneRLE(sctx, vec, n, absent)
}

// maxZoneMapBytes is the most bytes of a string or bytes value kept as a
// minimum or maximum in a zone map.
const maxZoneMapBytes = 32

// truncateMin returns min or, if it's a string or bytes value longer than
// maxZoneMapBytes, its prefix, which is still a lower bound.  A string is
// truncated at a rune boundary so it remains valid UTF-8.
func truncateMin(min super.Value) super.Value {
	switch min.Type().ID() {
	case super.IDString:
		if s := super.DecodeString(min.Bytes()); len(s) > maxZoneMapBytes {
			return super.NewString(s[:runeBoundary(s, maxZoneMapBytes)])
		}
	case super.IDBytes:
		if b := super.DecodeBytes(min.Bytes()); len(b) > maxZoneMapBytes {
			return super.NewBytes(b[:maxZoneMapBytes])
		}
	}
	return min
}

// truncateMax returns max or, if it's a string or bytes value longer than
// maxZoneMapBytes, its prefix with its last rune or byte incremented, which
// is greater than any value with the prefix and so is still an upper bound.
// If no rune or byte of the prefix can be incremented (e.g., all of the bytes
// are 0xff), max is returned.
func truncateMax(max super.Value) super.Value {
	switch max.Type().ID() {
	case super.IDString:
		if s := super.DecodeString(max.Bytes()); len(s) > maxZoneMapBytes {
			if s, ok := incrementString(s[:runeBoundary(s, maxZoneMapBytes)]); ok {
				return super.NewString(s)
			}
		}
	case super.IDBytes:
		if b := super.DecodeBytes(max.Bytes()); len(b) > maxZoneMapBytes {
			if b, ok := incrementBytes(b[:maxZoneMapBytes]); ok {
				return super.NewBytes(b)
			}
		}
	}
	return max
}

func runeBoundary(s string, n int) int {
	for n > 0 && !utf8.RuneStart(s[n]) {
		n--
	}
	return n
}

func incrementString(s string) (string, bool) {
	for len(s) > 0 {
		r, size := utf8.DecodeLastRuneInString(s)
		s = s[:len(s)-size]
		if r == utf8.MaxRune || (r == utf8.RuneError && size == 1) {
			continue
		}
		r++
		if r == 0xd800 {
			// Skip the surrogates, which aren't valid runes.
			r = 0xe000
		}
		return s + string(r), true
	}
	return "", false
}

func incrementBytes(b []byte) ([]byte, bool) {
	for i := len(b) - 1; i >= 0; i-- {
		if b[i] != 0xff {
			out := slices.Clone(b[:i+1])
			out[i]++
			return out, true
		}
	}
	return nil, false
}
