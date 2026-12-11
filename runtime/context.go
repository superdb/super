package runtime

import (
	"context"
	"sync"

	"github.com/superdb/super"
)

// Context provides states used by all procs to provide the outside context
// in which they are running.
type Context struct {
	context.Context
	// WaitGroup is used to ensure that goroutines complete cleanup work
	// (e.g., removing temporary files) before Cancel returns.
	WaitGroup sync.WaitGroup
	Sctx      *super.Context
	cancel    context.CancelFunc

	mu       sync.Mutex
	flushers []func() error
}

func NewContext(ctx context.Context, sctx *super.Context) *Context {
	ctx, cancel := context.WithCancel(ctx)
	return &Context{
		Context: ctx,
		cancel:  cancel,
		Sctx:    sctx,
	}
}

func DefaultContext() *Context {
	return NewContext(context.Background(), super.NewContext())
}

// OnFlush registers f to write changes the query has made but not yet written
// to a database (e.g., rows buffered by put), which is done by Flush.
func (c *Context) OnFlush(f func() error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.flushers = append(c.flushers, f)
}

// Flush calls the functions registered by OnFlush in the order they were
// registered and returns the first error.  It's called when the query's
// output is done and by the load operator before it commits so the changes
// are committed before those of the load.
func (c *Context) Flush() error {
	c.mu.Lock()
	flushers := c.flushers
	c.mu.Unlock()
	for _, f := range flushers {
		if err := f(); err != nil {
			return err
		}
	}
	return nil
}

// Cancel cancels the context.  Cancel must be called to ensure that operators
// complete cleanup work (e.g., removing temporary files).
func (c *Context) Cancel() {
	c.cancel()
	c.WaitGroup.Wait()
}
