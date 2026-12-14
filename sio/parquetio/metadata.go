package parquetio

import (
	"encoding/binary"
	"time"

	"github.com/apache/arrow-go/v18/arrow"
	"github.com/apache/arrow-go/v18/parquet/metadata"
	"github.com/apache/arrow-go/v18/parquet/pqarrow"
	"github.com/superdb/super"
	"github.com/superdb/super/pkg/field"
	"github.com/x448/float16"
)

func buildMetadataValue(sctx *super.Context, rgmd *metadata.RowGroupMetaData, colIndexes []int, colIndexToField map[int]*pqarrow.SchemaField) super.Value {
	var paths []field.Path
	var mins, maxs []super.Value
	m := super.NewMarshaler(sctx)
	for _, i := range colIndexes {
		min, max, path, ok := columnChunkStats(rgmd, i, colIndexToField[i].Field.Type)
		if !ok {
			continue
		}
		minVal, err := m.Marshal(min)
		if err != nil {
			panic(err)
		}
		maxVal, err := m.Marshal(max)
		if err != nil {
			panic(err)
		}
		paths = append(paths, path)
		mins = append(mins, minVal)
		maxs = append(maxs, maxVal)
	}
	// The stats are at the paths of the columns below min and max as for
	// BSUP zone maps (see bsup.ColumnWriter).
	var fields field.List
	for _, path := range paths {
		fields = append(fields, append(field.Path{"min"}, path...))
	}
	for _, path := range paths {
		fields = append(fields, append(field.Path{"max"}, path...))
	}
	vals := append(mins, maxs...)
	b, err := super.NewRecordBuilder(sctx, fields)
	if err != nil {
		panic(err)
	}
	var types []super.Type
	for _, val := range vals {
		types = append(types, val.Type())
		b.Append(val.Bytes())
	}
	bytes, err := b.Encode()
	if err != nil {
		panic(err)
	}
	return super.NewValue(b.Type(types), bytes)
}

func columnChunkStats(rgmd *metadata.RowGroupMetaData, col int, dt arrow.DataType) (min, max any, path []string, ok bool) {
	if _, ok := dt.(arrow.DecimalType); ok {
		// The statistics hold unscaled values, which don't bound the
		// float64 values the reader reads.
		return nil, nil, nil, false
	}
	ccmd, err := rgmd.ColumnChunk(col)
	if err != nil {
		return nil, nil, nil, false
	}
	stats, err := ccmd.Statistics()
	if stats == nil || !stats.HasMinMax() || err != nil {
		return nil, nil, nil, false
	}
	path = stats.Descr().ColumnPath()
	switch stats := stats.(type) {
	case *metadata.BooleanStatistics:
		return stats.Min(), stats.Max(), path, true
	case *metadata.ByteArrayStatistics:
		if id := dt.ID(); id == arrow.STRING || id == arrow.LARGE_STRING {
			return string(stats.Min()), string(stats.Max()), path, true
		}
		return stats.Min(), stats.Max(), path, true
	case *metadata.Float16Statistics:
		min := float16.Frombits(binary.LittleEndian.Uint16(stats.Min()))
		max := float16.Frombits(binary.LittleEndian.Uint16(stats.Max()))
		return min.Float32(), max.Float32(), path, true
	case *metadata.Float32Statistics:
		return stats.Min(), stats.Max(), path, true
	case *metadata.Float64Statistics:
		return stats.Min(), stats.Max(), path, true
	case *metadata.Int32Statistics:
		if arrow.IsUnsignedInteger(dt.ID()) {
			return uint32(stats.Min()), uint32(stats.Max()), path, true
		}
		multiplier := multiplier(dt)
		return int64(stats.Min()) * multiplier, int64(stats.Max()) * multiplier, path, true
	case *metadata.Int64Statistics:
		if arrow.IsUnsignedInteger(dt.ID()) {
			return uint64(stats.Min()), uint64(stats.Max()), path, true
		}
		multiplier := multiplier(dt)
		return stats.Min() * multiplier, stats.Max() * multiplier, path, true
	}
	// Other statistics (INT96 and FIXED_LEN_BYTE_ARRAY, e.g., of UUIDs)
	// aren't decoded.
	return nil, nil, nil, false
}

func multiplier(dt arrow.DataType) int64 {
	if dt.ID() == arrow.DATE32 {
		return int64(24 * time.Hour)
	}
	if twu, ok := dt.(arrow.TemporalWithUnit); ok {
		return int64(twu.TimeUnit().Multiplier())
	}
	return 1
}
