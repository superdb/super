package super_test

import (
	"sync"
	"testing"
	"testing/synctest"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/superdb/super"
)

func TestContextLookupByValueAndLookupTypeValue(t *testing.T) {
	sctx := super.NewContext()
	recType := sctx.MustLookupTypeRecord(nil)

	tv := super.EncodeTypeValue(recType)
	typ, err := sctx.LookupByValue(tv)
	require.NoError(t, err)
	assert.Equal(t, recType, typ)

	// Overwriting tv should not affect sctx's cached type value for recType.
	super.AppendTypeValue(tv[:0], super.TypeNull)
	val := sctx.LookupTypeValue(recType)
	assert.Exactly(t, super.EncodeTypeValue(recType), []byte(val.Bytes()))
}

func TestContextLookupTypeNamedErrors(t *testing.T) {
	sctx := super.NewContext()

	_, err := sctx.LookupTypeNamed("\xff", super.TypeNull)
	assert.EqualError(t, err, `bad type name "\xff": invalid UTF-8`)

	_, err = sctx.LookupTypeNamed("null", super.TypeNull)
	assert.EqualError(t, err, `named type collides with primitive type: null`)
}

func TestContextLookupTypeNamedAndLookupTypeDef(t *testing.T) {
	sctx := super.NewContext()

	assert.Nil(t, sctx.LookupByName("x"))

	named1, err := sctx.LookupTypeNamed("x", super.TypeNull)
	require.NoError(t, err)
	assert.Same(t, named1, sctx.LookupByName("x"))
}

func TestBindTypeNamedWakesAllWaiters(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		sctx := super.NewContext()
		named, patch, err := sctx.DeclareTypeNamed("foo")
		require.NoError(t, err)
		require.GreaterOrEqual(t, patch, 0)

		const n = 8
		var wg sync.WaitGroup
		for range n {
			wg.Go(func() {
				// "foo" is declared but unbound, so this blocks in Wait.
				typ, p, err := sctx.DeclareTypeNamed("foo")
				assert.NoError(t, err)
				assert.Equal(t, -1, p)
				assert.Equal(t, super.TypeInt64, typ.Type)
			})
		}
		// Return only once every waiter is parked on the condition variable.
		synctest.Wait()

		sctx.BindTypeNamed(patch, named, super.TypeInt64)

		// With Signal (the old way) instead of Broadcast (the new way),
		// only one waiter wakes. The rest stay blocked, and synctest
		// reports a deadlock here instead of hanging.
		wg.Wait()
	})
}

func TestContextUnionOfOptionsAndSupers(t *testing.T) {
	// The members of a union are sorted so a union of the same types in any
	// order is the same type, including option and super members.
	sctx := super.NewContext()
	for _, types := range [][]super.Type{
		{sctx.LookupTypeOption(super.TypeInt64), sctx.LookupTypeOption(super.TypeString)},
		{sctx.MustLookupTypeSuper(super.TypeInt64), sctx.MustLookupTypeSuper(super.TypeString)},
	} {
		u1 := sctx.MustLookupTypeUnion([]super.Type{types[0], types[1]})
		u2 := sctx.MustLookupTypeUnion([]super.Type{types[1], types[0]})
		assert.Same(t, u1, u2)
		assert.Equal(t, types, u1.Types)
	}
}

func TestContextLookupByValueConcurrentNamedRecord(t *testing.T) {
	src := super.NewContext()
	named, err := src.LookupTypeNamed("pt", src.MustLookupTypeRecord([]super.Field{
		super.NewField("a", super.TypeInt64),
		super.NewField("b", super.TypeString),
	}))
	require.NoError(t, err)
	tv := super.EncodeTypeValue(named)
	for range 20000 {
		sctx := super.NewContext()
		var wg sync.WaitGroup
		errs := make(chan error, 2)
		for range 2 {
			wg.Add(1)
			go func() {
				defer wg.Done()
				_, err := sctx.LookupByValue(tv)
				errs <- err
			}()
		}
		wg.Wait()
		close(errs)
		for err := range errs {
			require.NoError(t, err)
		}
	}
}
