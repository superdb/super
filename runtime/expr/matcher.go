package expr

import (
	"bytes"
	"regexp"
	"unicode"
	"unicode/utf8"

	"github.com/superdb/super"
	"github.com/superdb/super/pkg/regexplit"
	"github.com/superdb/super/pkg/stringsearch"
	"github.com/superdb/super/runtime/sam/expr"
	"github.com/superdb/super/vector"
)

// A StringMatcher tests strings of a flat string vector: all of them if index
// is nil, and otherwise only the strings at the slots in index, in that order.
// The result has one value for each string tested.
type StringMatcher interface {
	Match(vec *vector.String, index []uint32) *vector.Bool
}

// matchLen returns the number of strings a StringMatcher tests in vec.
func matchLen(vec *vector.String, index []uint32) uint32 {
	if index != nil {
		return uint32(len(index))
	}
	return vec.Len()
}

// matchSlot returns the slot in vec of the kth string a StringMatcher tests.
func matchSlot(index []uint32, k uint32) uint32 {
	if index != nil {
		return index[k]
	}
	return k
}

// stringMatch is true for strings that m matches.  Unlike search, it doesn't
// look into other values.
type stringMatch struct {
	sctx *super.Context
	name string
	m    StringMatcher
	e    Evaluator
}

// NewStringMatch returns an Evaluator for matching the strings of e with m,
// where name identifies the operation in errors.
func NewStringMatch(sctx *super.Context, name string, m StringMatcher, e Evaluator) Evaluator {
	return &stringMatch{sctx, name, m, e}
}

func (s *stringMatch) Eval(this vector.Any) vector.Any {
	return s.apply(s.e.Eval(this))
}

func (s *stringMatch) apply(vec vector.Any) vector.Any {
	return vector.Apply(vector.ApplyRipUnions|vector.ApplyRipSupers|vector.ApplyRipOptions, s.eval, vec)
}

func (s *stringMatch) eval(vecs ...vector.Any) vector.Any {
	// Catch per type, after Apply has split up any dynamic vector, so a null
	// or error in mixed-type input is caught like one in uniform input.
	if out, ok := Catch(s.sctx, CatchAll & ^CatchOption, vecs[0], s.name); ok {
		return out
	}
	vec := vector.Under(vecs[0])
	switch vec.Kind() {
	case vector.KindString:
		return matchStrings(s.m, vec)
	case vector.KindOption:
		// Match the string in a some.  A none matches nothing.  (Apply has
		// ripped the option, so it's all some or all none.)
		opt := vector.UnderOption(vec)
		if _, ok := opt.Any.(*vector.None); ok {
			return vector.NewFalse(vec.Len())
		}
		return s.apply(opt.Any)
	}
	return vector.NewConstBool(false, vec.Len())
}

// matchStrings applies m to vec, which must be a vector of strings, testing
// only the strings a View selects and each value of a Dict or Const only
// once.  (A View is never of another View, a Dict, or a Const, since
// vector.Pick doesn't make one.)
func matchStrings(m StringMatcher, vec vector.Any) *vector.Bool {
	switch vec := vec.(type) {
	case *vector.String:
		return m.Match(vec, nil)
	case *vector.View:
		return m.Match(vec.Any.(*vector.String), vec.Index)
	case *vector.Const:
		if matchStrings(m, vec.Any).IsSet(0) {
			return vector.NewTrue(vec.Len())
		}
		return vector.NewFalse(vec.Len())
	case *vector.Dict:
		vals := matchStrings(m, vec.Any)
		out := vector.NewFalse(vec.Len())
		for i, k := range vec.Index {
			if vals.IsSet(uint32(k)) {
				out.Set(uint32(i))
			}
		}
		return out
	}
	panic(vector.Format(vec))
}

// NewContainsMatcher returns a StringMatcher for strings containing lit.
func NewContainsMatcher(lit string) StringMatcher {
	return &containsMatcher{[]byte(lit)}
}

type containsMatcher struct {
	lit []byte
}

func (c *containsMatcher) Match(vec *vector.String, index []uint32) *vector.Bool {
	out := vector.NewFalse(matchLen(vec, index))
	table := vec.Table()
	for k := range out.Len() {
		if bytes.Contains(table.Bytes(matchSlot(index, k)), c.lit) {
			out.Set(k)
		}
	}
	return out
}

// NewEqualMatcher returns a StringMatcher for strings equal to lit.
func NewEqualMatcher(lit string) StringMatcher {
	return &equalMatcher{[]byte(lit)}
}

type equalMatcher struct {
	lit []byte
}

func (e *equalMatcher) Match(vec *vector.String, index []uint32) *vector.Bool {
	out := vector.NewFalse(matchLen(vec, index))
	table := vec.Table()
	if index != nil {
		for k := range out.Len() {
			if bytes.Equal(table.Bytes(index[k]), e.lit) {
				out.Set(k)
			}
		}
	} else {
		for k := range out.Len() {
			if bytes.Equal(table.Bytes(k), e.lit) {
				out.Set(k)
			}
		}
	}
	return out
}

// NewPrefixMatcher returns a StringMatcher for strings starting with lit.
func NewPrefixMatcher(lit string) StringMatcher {
	return &prefixMatcher{[]byte(lit)}
}

type prefixMatcher struct {
	lit []byte
}

func (p *prefixMatcher) Match(vec *vector.String, index []uint32) *vector.Bool {
	out := vector.NewFalse(matchLen(vec, index))
	table := vec.Table()
	if index != nil {
		for k := range out.Len() {
			if bytes.HasPrefix(table.Bytes(index[k]), p.lit) {
				out.Set(k)
			}
		}
	} else {
		for k := range out.Len() {
			if bytes.HasPrefix(table.Bytes(k), p.lit) {
				out.Set(k)
			}
		}
	}
	return out
}

// NewSuffixMatcher returns a StringMatcher for strings ending with lit.
func NewSuffixMatcher(lit string) StringMatcher {
	return &suffixMatcher{[]byte(lit)}
}

type suffixMatcher struct {
	lit []byte
}

func (s *suffixMatcher) Match(vec *vector.String, index []uint32) *vector.Bool {
	out := vector.NewFalse(matchLen(vec, index))
	table := vec.Table()
	if index != nil {
		for k := range out.Len() {
			if bytes.HasSuffix(table.Bytes(index[k]), s.lit) {
				out.Set(k)
			}
		}
	} else {
		for k := range out.Len() {
			if bytes.HasSuffix(table.Bytes(k), s.lit) {
				out.Set(k)
			}
		}
	}
	return out
}

// NewContainsFoldMatcher returns a StringMatcher for strings containing lit,
// ignoring case as expr.StringContainsFold does.
func NewContainsFoldMatcher(lit string) StringMatcher {
	return &containsFoldMatcher{lit}
}

type containsFoldMatcher struct {
	lit string
}

func (c *containsFoldMatcher) Match(vec *vector.String, index []uint32) *vector.Bool {
	out := vector.NewFalse(matchLen(vec, index))
	table := vec.Table()
	for k := range out.Len() {
		if expr.StringContainsFold(table.UnsafeString(matchSlot(index, k)), c.lit) {
			out.Set(k)
		}
	}
	return out
}

// asciiContainsFoldMatcher is a faster containsFoldMatcher for a literal whose
// only letters with case variants are ASCII.
type asciiContainsFoldMatcher struct {
	finder *stringsearch.CaseFinder
}

func (a *asciiContainsFoldMatcher) Match(vec *vector.String, index []uint32) *vector.Bool {
	out := vector.NewFalse(matchLen(vec, index))
	table := vec.Table()
	for k := range out.Len() {
		if a.finder.Next(table.UnsafeString(matchSlot(index, k))) >= 0 {
			out.Set(k)
		}
	}
	return out
}

// regexpMatcher runs re on the strings that contain lit, a literal that every
// match of re contains (see regexplit.Required), or on all strings if lit is
// nil.
type regexpMatcher struct {
	re  *regexp.Regexp
	lit []byte
}

func (r *regexpMatcher) Match(vec *vector.String, index []uint32) *vector.Bool {
	out := vector.NewFalse(matchLen(vec, index))
	table := vec.Table()
	for k := range out.Len() {
		s := table.Bytes(matchSlot(index, k))
		if r.lit != nil && !bytes.Contains(s, r.lit) {
			continue
		}
		if r.re.Match(s) {
			out.Set(k)
		}
	}
	return out
}

// NewRegexpMatcher returns a StringMatcher for strings that re matches.  It
// avoids the regexp engine when re is a literal or a case-insensitive literal.
func NewRegexpMatcher(re *regexp.Regexp) StringMatcher {
	literal, fold, ok := regexplit.Literal(re.String())
	switch {
	case !ok:
		m := &regexpMatcher{re: re}
		if lit := regexplit.Required(re.String()); lit != "" {
			m.lit = []byte(lit)
		}
		return m
	case !fold:
		return NewContainsMatcher(literal)
	}
	var m StringMatcher
	if asciiFoldOnly(literal) {
		m = &asciiContainsFoldMatcher{stringsearch.NewCaseFinder(literal)}
	} else {
		m = NewContainsFoldMatcher(literal)
	}
	if variants := regexplit.OddFoldVariants(literal); len(variants) > 0 {
		f := &foldFallbackMatcher{StringMatcher: m, re: re}
		for _, v := range variants {
			f.variants = append(f.variants, []byte(v))
		}
		m = f
	}
	return m
}

// asciiFoldOnly reports whether ignoring ASCII case is enough to match literal
// ignoring case, i.e., it has no non-ASCII letter with a case variant (or one
// that NewCaseFinder's lowering would change).
func asciiFoldOnly(literal string) bool {
	for _, r := range literal {
		if r >= utf8.RuneSelf && (unicode.SimpleFold(r) != r || unicode.ToLower(r) != r) {
			return false
		}
	}
	return true
}

// foldFallbackMatcher completes a case-insensitive literal StringMatcher, which
// misses case variants of the literal's letters whose UTF-8 encodings have a
// different length (e.g., the Kelvin sign for "k").  It falls back to re for
// strings that the StringMatcher doesn't match but that contain any of those
// variants.
type foldFallbackMatcher struct {
	StringMatcher
	re       *regexp.Regexp
	variants [][]byte
}

func (f *foldFallbackMatcher) Match(vec *vector.String, index []uint32) *vector.Bool {
	out := f.StringMatcher.Match(vec, index)
	table := vec.Table()
	for k := range out.Len() {
		if out.IsSet(k) {
			continue
		}
		s := table.Bytes(matchSlot(index, k))
		for _, v := range f.variants {
			if bytes.Contains(s, v) {
				if f.re.Match(s) {
					out.Set(k)
				}
				break
			}
		}
	}
	return out
}
