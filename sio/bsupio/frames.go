package bsupio

import (
	"context"
	"errors"
	"io"

	"github.com/superdb/super"
	"github.com/superdb/super/bsup"
	"github.com/superdb/super/bsup/loader"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/scode"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vio"
)

// FrameStats holds the offset of a column frame of a BSUP file and the
// minimum and maximum of the values at a path in the frame (from the frame's
// zone map).  Min and Max are nil if the frame has no zone map for the path
// (e.g., the path isn't a column of the frame).
type FrameStats struct {
	Offset   int64
	Min, Max *super.Value
}

// ReadFrameStats returns the stats of the values at path for each column frame
// of the BSUP file r from the zone maps in its super footers, without reading
// any frame data.  It returns false if r has frames without zone maps (e.g.,
// row frames), which then must be read in full.
func ReadFrameStats(sctx *super.Context, r io.ReaderAt, path field.Path) ([]FrameStats, bool, error) {
	minPath := append(field.Path{bsup.ZoneMapMin}, path...)
	maxPath := append(field.Path{bsup.ZoneMapMax}, path...)
	projection := field.NewProjection([]field.Path{{bsup.ZoneMapOffset}, minPath, maxPath})
	var stats []FrameStats
	offs, ok, err := bsup.NewSeekable(sctx, r).FilterFrames(func(zoneMaps *bsup.ColFrame) ([]uint64, error) {
		fl, err := loader.NewFrameLoader(sctx, zoneMaps)
		if err != nil {
			return nil, err
		}
		vec := fl.Load(projection)
		var b scode.Builder
		var offs []uint64
		for slot := range vec.Len() {
			rec := vector.ValueAt(&b, vec, slot).Copy()
			off := rec.Deref(bsup.ZoneMapOffset)
			if off == nil || off.Type() != super.TypeUint64 {
				return nil, errors.New("BSUP zone map records have no uint64 offset")
			}
			offs = append(offs, off.Uint())
			stats = append(stats, FrameStats{
				Min: present(rec.DerefPath(minPath)),
				Max: present(rec.DerefPath(maxPath)),
			})
		}
		return offs, nil
	})
	if err != nil || !ok {
		return nil, ok, err
	}
	if len(offs) != len(stats) {
		return nil, false, errors.New("BSUP zone maps don't match frame offsets")
	}
	for k := range stats {
		stats[k].Offset = offs[k]
	}
	return stats, true, nil
}

// present returns val unless it's nil or missing (i.e., the zone map has no
// stats for the path in a frame).
func present(val *super.Value) *super.Value {
	if val == nil || val.Type() == super.TypeMissing || val.IsError() {
		return nil
	}
	return val
}

// NewFramesReader returns a reader of the column frames of the BSUP file r at
// offs, which are offsets returned by ReadFrameStats.
func NewFramesReader(ctx context.Context, sctx *super.Context, r io.ReaderAt, offs []int64) (vio.Puller, error) {
	fit := bsup.NewOffsetsSeekable(bsup.NewSeekable(sctx, r), offs)
	return newDispatcher(ctx, sctx, fit, nil, &vio.Progress{}, 1)
}
