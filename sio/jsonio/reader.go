package jsonio

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"sync"
	"sync/atomic"

	"github.com/bytedance/sonic/ast"

	"github.com/superdb/super"
	"github.com/superdb/super/pkg/byteconv"
	"github.com/superdb/super/pkg/field"
	"github.com/superdb/super/sio/jsonio/jsonvec"
	"github.com/superdb/super/vector"
	"github.com/superdb/super/vector/vio"
)

const defaultInputCap = 10 * 1024

// defaultByteCap bounds the raw input bytes in a batch so that inputs with
// large values don't produce huge batches.  Inputs with small values hit
// defaultInputCap first.  Memory-constrained environments (e.g., wasm) may
// want a smaller cap via ReaderOpts.InputCapBytes.
const defaultByteCap = 16 * 1024 * 1024

type ReaderOpts struct {
	// InputCapBytes limits the raw input bytes in a batch.  Zero means
	// defaultByteCap.
	InputCapBytes int
	// Maps causes objects that look like maps (see jsonvec.MapPaths.Detect)
	// to be read as maps with string keys rather than as records.  Once the
	// objects at a path are maps, they're maps in batches built afterward
	// too.  (With concurrent readers, batches earlier in the input may be
	// built afterward.)
	Maps bool
}

type Reader struct {
	sctx       *super.Context
	ctx        context.Context
	stream     *stream
	byteCap    int
	projection field.Projection
	// maps holds the paths whose objects are maps if opts.Maps is set.
	maps   *jsonvec.MapPaths
	mapsMu sync.Mutex

	hasClosed atomic.Bool
}

// NewReader returns a Reader that parses input in batches of at most
// inputCap values or about opts.InputCapBytes bytes, whichever is reached
// first.  Zero means the default for either limit.
func NewReader(ctx context.Context, sctx *super.Context, r io.Reader, p vio.Pushdown, concurrentReaders, inputCap int, opts ReaderOpts) *Reader {
	if inputCap == 0 {
		inputCap = defaultInputCap
	}
	byteCap := opts.InputCapBytes
	if byteCap == 0 {
		byteCap = defaultByteCap
	}
	var proj field.Projection
	var maps *jsonvec.MapPaths
	if opts.Maps {
		maps = &jsonvec.MapPaths{}
	}
	if p != nil {
		// Type-only projections aren't supported so the data for
		// those paths is read.
		proj = p.Projection().NoTypes()
	}
	return &Reader{
		sctx:       sctx,
		ctx:        ctx,
		byteCap:    byteCap,
		stream:     newStream(ctx, r, concurrentReaders, inputCap, byteCap),
		projection: proj,
		maps:       maps,
	}
}

func (r *Reader) Pull(done bool) (vector.Any, error) {
	return r.ConcurrentPull(done, 0)
}

func (r *Reader) ConcurrentPull(done bool, _ int) (vector.Any, error) {
	if done {
		return nil, r.close()
	}
	table, start, err := r.stream.next()
	if table == nil || err != nil {
		r.close()
		return nil, err
	}
	builder, err := r.build(table, start)
	putBytesTable(table, r.byteCap)
	if err != nil {
		r.close()
		return nil, err
	}
	return jsonvec.Materialize(r.sctx, builder), nil
}

func (r *Reader) build(table *vector.BytesTable, start int) (jsonvec.Builder, error) {
	var maps *jsonvec.MapPaths
	if r.maps != nil {
		maps = r.mapPaths()
	}
	for {
		builder := r.newBuilder(maps)
		for i := range table.Len() {
			if err := ast.Preorder(byteconv.UnsafeString(table.Bytes(i)), builder, nil); err != nil {
				return nil, preorderErr(i, start, table, err)
			}
		}
		if r.maps == nil {
			return builder, nil
		}
		// If more objects look like maps, build the batch again with
		// them as maps.
		var ok bool
		if maps, ok = r.detectMaps(builder.Value()); !ok {
			return builder, nil
		}
	}
}

// mapPaths returns a copy of r's map paths.
func (r *Reader) mapPaths() *jsonvec.MapPaths {
	r.mapsMu.Lock()
	defer r.mapsMu.Unlock()
	return r.maps.Clone()
}

// detectMaps adds the paths of the records in v that look like maps to r's map
// paths and returns a copy of them and true if it added any.
func (r *Reader) detectMaps(v jsonvec.Value) (*jsonvec.MapPaths, bool) {
	r.mapsMu.Lock()
	defer r.mapsMu.Unlock()
	if !r.maps.Detect(v) {
		return nil, false
	}
	return r.maps.Clone(), true
}

func preorderErr(idx uint32, start int, table *vector.BytesTable, err error) error {
	b := table.RawBytes()
	off := int(table.RawOffsets()[idx])
	lineNum := start + bytes.Count(b[:off], []byte{'\n'})
	if i := firstNonWhitespaceCharacter(b[off:]); i != -1 {
		lineNum += bytes.Count(b[off:off+i], []byte{'\n'})
	}
	return fmt.Errorf("line %d: %w", lineNum, err)
}

func (r *Reader) newBuilder(maps *jsonvec.MapPaths) jsonvec.Builder {
	if r.projection != nil {
		return jsonvec.NewProjectionBuilder(r.projection.Paths(), maps)
	}
	return jsonvec.NewMapBuilder(maps)
}

func (r *Reader) close() error {
	if r.hasClosed.CompareAndSwap(false, true) {
		r.stream.close()
	}
	return nil
}
