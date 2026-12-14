// Command unicode generates crates/superdb-compiler/src/goregexp/
// gounicode/tables.rs, the Unicode tables of the Go toolchain that builds
// it (Go 1.27, Unicode 17.0.0), so that goregexp parses \p{...} classes
// and case folds as Go's regexp/syntax does whatever Unicode version
// Rust's standard library and regex_syntax implement.  It is a copy of
// crates/superdb-runtime/gen/unicode (the runtime's tables).
//
// Run it from this directory (rustfmt must be on PATH):
//
//	go run . ../../src/goregexp/gounicode/tables.rs
//
// It writes:
//
//   - CASE_RANGES: unicode.CaseRanges, for unicode.ToUpper, ToLower and
//     SimpleFold.
//   - FOLD_ORBIT: the pairs where unicode.SimpleFold differs from the
//     mapping CaseRanges implies (unicode's unexported caseOrbit and
//     asciiFold tables).
//   - GC_RUNS, SCRIPT_RUNS: the general categories of unicode.Categories
//     (which partition the code points) and the scripts of
//     unicode.Scripts, as runs of code points.
//   - UNICODE_CLASSES: what regexp/syntax's unicodeTable returns for each
//     name \p{...} accepts (canonicalized), with tables as sets of
//     categories, a script, or explicit ranges (regexp/syntax's own
//     tables), and fold tables (unicode.FoldCategory, unicode.FoldScript)
//     as a flag, since each is the case-fold orbits of its table.
//
// Before writing, it checks its tables against the unicode package
// (every code point) and against regexp/syntax.Parse (every name, with and
// without case folding).
package main

import (
	"bytes"
	"fmt"
	"os"
	"os/exec"
	"regexp/syntax"
	"slices"
	"sort"
	"strings"
	"unicode"
)

const maxRune = unicode.MaxRune

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "usage: go run . <output.rs>")
		os.Exit(2)
	}
	var b bytes.Buffer
	emit(&b)
	if err := os.WriteFile(os.Args[1], b.Bytes(), 0o644); err != nil {
		fatal("%v", err)
	}
	cmd := exec.Command("rustfmt", "--edition", "2024", os.Args[1])
	cmd.Stdout, cmd.Stderr = os.Stdout, os.Stderr
	if err := cmd.Run(); err != nil {
		fatal("rustfmt: %v", err)
	}
}

func fatal(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "gen/unicode: "+format+"\n", args...)
	os.Exit(1)
}

// A rune class: sorted, disjoint, non-adjacent ranges.
type class [][2]rune

func clean(c class) class {
	slices.SortFunc(c, func(a, b [2]rune) int {
		if a[0] != b[0] {
			return int(a[0] - b[0])
		}
		return int(b[1] - a[1])
	})
	var out class
	for _, r := range c {
		if n := len(out); n > 0 && r[0] <= out[n-1][1]+1 {
			out[n-1][1] = max(out[n-1][1], r[1])
			continue
		}
		out = append(out, r)
	}
	return out
}

func negate(c class) class {
	var out class
	next := rune(0)
	for _, r := range c {
		if next < r[0] {
			out = append(out, [2]rune{next, r[0] - 1})
		}
		next = r[1] + 1
	}
	if next <= maxRune {
		out = append(out, [2]rune{next, maxRune})
	}
	return out
}

func tableClass(t *unicode.RangeTable) class {
	var c class
	for _, r := range t.R16 {
		for x := rune(r.Lo); x <= rune(r.Hi); x += rune(r.Stride) {
			c = append(c, [2]rune{x, x})
		}
	}
	for _, r := range t.R32 {
		for x := rune(r.Lo); x <= rune(r.Hi); x += rune(r.Stride) {
			c = append(c, [2]rune{x, x})
		}
	}
	return clean(c)
}

// convertCase is unicode's convertCase.
func convertCase(cs int, r rune, cr *unicode.CaseRange) rune {
	delta := cr.Delta[cs]
	if delta > maxRune {
		return rune(cr.Lo) + ((r-rune(cr.Lo))&^1 | rune(cs&1))
	}
	return r + delta
}

func lookupCaseRange(r rune) *unicode.CaseRange {
	for i := range unicode.CaseRanges {
		cr := &unicode.CaseRanges[i]
		if rune(cr.Lo) <= r && r <= rune(cr.Hi) {
			return cr
		}
	}
	return nil
}

// defaultFold is unicode.SimpleFold without its caseOrbit and asciiFold
// tables.
func defaultFold(r rune) rune {
	if cr := lookupCaseRange(r); cr != nil {
		if l := convertCase(unicode.LowerCase, r, cr); l != r {
			return l
		}
		return convertCase(unicode.UpperCase, r, cr)
	}
	return r
}

// The two-letter categories, which partition the code points.
func baseCategories() []string {
	var names []string
	for name := range unicode.Categories {
		if len(name) == 2 && name != "LC" {
			names = append(names, name)
		}
	}
	sort.Strings(names)
	return names
}

// A table reference in UNICODE_CLASSES.
type tableRef struct {
	gc     uint64 // set of base categories, or
	script int    // index in scripts plus one, or
	ranges string // name of a ranges static
}

func emit(b *bytes.Buffer) {
	// Case ranges.
	for i := 1; i < len(unicode.CaseRanges); i++ {
		if unicode.CaseRanges[i-1].Hi >= unicode.CaseRanges[i].Lo {
			fatal("CaseRanges not sorted")
		}
	}
	var orbit [][2]rune
	for r := rune(0); r <= maxRune; r++ {
		if f := unicode.SimpleFold(r); f != defaultFold(r) {
			orbit = append(orbit, [2]rune{r, f})
		}
	}

	// General categories as runs.
	bases := baseCategories()
	if len(bases) > 64 {
		fatal("too many categories")
	}
	gc := make([]int8, maxRune+1)
	for i := range gc {
		gc[i] = -1
	}
	for i, name := range bases {
		for _, rg := range tableClass(unicode.Categories[name]) {
			for r := rg[0]; r <= rg[1]; r++ {
				if gc[r] >= 0 {
					fatal("%U in %s and %s", r, bases[gc[r]], name)
				}
				gc[r] = int8(i)
			}
		}
	}
	for r, g := range gc {
		if g < 0 {
			fatal("%U in no category", r)
		}
	}
	gcMask := map[string]uint64{}
	for name, t := range unicode.Categories {
		var mask uint64
		for _, rg := range tableClass(t) {
			for r := rg[0]; r <= rg[1]; r++ {
				mask |= 1 << gc[r]
			}
		}
		var want class
		for r, g := range gc {
			if mask&(1<<g) != 0 {
				want = append(want, [2]rune{rune(r), rune(r)})
			}
		}
		if !slices.Equal(clean(want), tableClass(t)) {
			fatal("category %s isn't a union of categories", name)
		}
		gcMask[name] = mask
	}

	// Scripts as runs.
	var scripts []string
	for name := range unicode.Scripts {
		scripts = append(scripts, name)
	}
	sort.Strings(scripts)
	if len(scripts) >= 255 {
		fatal("too many scripts")
	}
	sc := make([]uint8, maxRune+1)
	for i := range sc {
		sc[i] = 0xFF
	}
	for i, name := range scripts {
		for _, rg := range tableClass(unicode.Scripts[name]) {
			for r := rg[0]; r <= rg[1]; r++ {
				if sc[r] != 0xFF {
					fatal("%U in scripts %s and %s", r, scripts[sc[r]], name)
				}
				sc[r] = uint8(i)
			}
		}
	}

	// Names \p{...} accepts, as regexp/syntax resolves them.
	ranges := map[string]class{
		"ANY":   {{0, maxRune}},
		"ASCII": {{0, 0x7F}},
	}
	asciiFold := class{{0, 0x7F}, {0x17F, 0x17F}, {0x212A, 0x212A}}
	foldTable := func(t *unicode.RangeTable) class {
		if t == nil {
			return nil
		}
		return tableClass(t)
	}
	// fold is the table of code points case folding adds (nil for none).
	type entry struct {
		tab    *tableRef
		fold   class
		negate bool
	}
	scriptIndex := func(name string) int { return slices.Index(scripts, name) + 1 }
	lookup := func(name string) (entry, bool) {
		switch name {
		case "Any":
			return entry{&tableRef{ranges: "ANY"}, ranges["ANY"], false}, true
		case "Assigned":
			return entry{&tableRef{gc: gcMask["Cn"]}, tableClass(unicode.Cn), true}, true
		case "Ascii":
			return entry{&tableRef{ranges: "ASCII"}, asciiFold, false}, true
		case "Lc":
			return entry{&tableRef{gc: gcMask["LC"]}, foldTable(unicode.FoldCategory["LC"]), false}, true
		}
		if unicode.Categories[name] != nil {
			return entry{&tableRef{gc: gcMask[name]}, foldTable(unicode.FoldCategory[name]), false}, true
		}
		if unicode.Scripts[name] != nil {
			return entry{&tableRef{script: scriptIndex(name)}, foldTable(unicode.FoldScript[name]), false}, true
		}
		for alias, actual := range unicode.CategoryAliases {
			if canonicalName(alias) == name {
				return entry{&tableRef{gc: gcMask[actual]}, foldTable(unicode.FoldCategory[actual]), false}, true
			}
		}
		for actual := range unicode.Scripts {
			if canonicalName(actual) == name {
				return entry{&tableRef{script: scriptIndex(actual)}, foldTable(unicode.FoldScript[actual]), false}, true
			}
		}
		return entry{}, false
	}
	candidates := map[string]bool{"Any": true, "Assigned": true, "Ascii": true, "Lc": true}
	for name := range unicode.Categories {
		candidates[canonicalName(name)] = true
	}
	for name := range unicode.CategoryAliases {
		candidates[canonicalName(name)] = true
	}
	for name := range unicode.Scripts {
		candidates[canonicalName(name)] = true
	}
	var names []string
	for name := range candidates {
		names = append(names, name)
	}
	sort.Strings(names)
	entries := map[string]entry{}
	for _, name := range names {
		e, ok := lookup(name)
		if !ok {
			fatal("no table for %s", name)
		}
		entries[name] = e
	}

	// Check the entries against regexp/syntax.
	refClass := func(t *tableRef) class {
		var c class
		switch {
		case t.ranges != "":
			return ranges[t.ranges]
		case t.script != 0:
			for r, s := range sc {
				if int(s) == t.script-1 {
					c = append(c, [2]rune{rune(r), rune(r)})
				}
			}
		default:
			for r, g := range gc {
				if t.gc&(1<<g) != 0 {
					c = append(c, [2]rune{rune(r), rune(r)})
				}
			}
		}
		return clean(c)
	}
	for _, name := range names {
		e := entries[name]
		for _, fold := range []bool{false, true} {
			c := refClass(e.tab)
			if fold && e.fold != nil {
				// The Rust side folds the table instead.
				closed := closure(c)
				if !slices.Equal(clean(append(slices.Clone(c), e.fold...)), closed) {
					fatal("%s: fold table isn't the table's case closure", name)
				}
				c = closed
			}
			if e.negate {
				c = negate(c)
			}
			expr := `\p{` + name + `}`
			if fold {
				expr = `(?i)` + expr
			}
			if got := parsedClass(expr); !slices.Equal(got, c) {
				fatal("%s: tables don't match regexp/syntax", expr)
			}
		}
	}

	// Write it all.
	fmt.Fprintf(b, `//! Go's Unicode tables (Unicode %s, from Go's %s packages).
//!
//! Generated by crates/superdb-compiler/gen/unicode; do not edit.

`, unicode.Version, "`unicode` and `regexp/syntax`")
	fmt.Fprintf(b, "/// The Unicode version of these tables (Go's `unicode.Version`).\n")
	fmt.Fprintf(b, "pub const VERSION: &str = %q;\n\n", unicode.Version)
	fmt.Fprintf(b, "/// Go's `unicode.UpperLower`.\npub const UPPER_LOWER: i32 = %d;\n\n", unicode.UpperLower)
	fmt.Fprintf(b, "/// Go's `unicode.CaseRanges`: lo, hi, and the upper, lower and title\n/// deltas.\n")
	fmt.Fprintf(b, "pub static CASE_RANGES: &[(u32, u32, [i32; 3])] = &[\n")
	for _, cr := range unicode.CaseRanges {
		fmt.Fprintf(b, "(0x%X, 0x%X, [%d, %d, %d]),\n", cr.Lo, cr.Hi, cr.Delta[0], cr.Delta[1], cr.Delta[2])
	}
	fmt.Fprintf(b, "];\n\n")
	fmt.Fprintf(b, "/// The code points whose `unicode.SimpleFold` isn't the one\n/// [`CASE_RANGES`] implies, and their `SimpleFold`.\n")
	fmt.Fprintf(b, "pub static FOLD_ORBIT: &[(u32, u32)] = &[\n")
	for _, p := range orbit {
		fmt.Fprintf(b, "(0x%X, 0x%X),\n", p[0], p[1])
	}
	fmt.Fprintf(b, "];\n\n")

	fmt.Fprintf(b, "/// The general categories (Go's two-letter `unicode.Categories`),\n/// which partition the code points.\n")
	fmt.Fprintf(b, "pub static GC_NAMES: &[&str] = &[\n")
	for _, name := range bases {
		fmt.Fprintf(b, "%q,\n", name)
	}
	fmt.Fprintf(b, "];\n\n")
	fmt.Fprintf(b, "/// The general category of each run of code points: `start << 8 |\n/// index` in [`GC_NAMES`], the run ending where the next starts.\n")
	writeRuns(b, "GC_RUNS", func(r int) int { return int(gc[r]) })
	fmt.Fprintf(b, "/// Go's `unicode.Scripts`.\n")
	fmt.Fprintf(b, "pub static SCRIPT_NAMES: &[&str] = &[\n")
	for _, name := range scripts {
		fmt.Fprintf(b, "%q,\n", name)
	}
	fmt.Fprintf(b, "];\n\n")
	fmt.Fprintf(b, "/// The script of each run of code points: `start << 8 | index` in\n/// [`SCRIPT_NAMES`] (0xFF for none), the run ending where the next starts.\n")
	writeRuns(b, "SCRIPT_RUNS", func(r int) int { return int(sc[r]) })

	var statics []string
	for name := range ranges {
		statics = append(statics, name)
	}
	sort.Strings(statics)
	for _, name := range statics {
		used := false
		for _, e := range entries {
			used = used || e.tab.ranges == name
		}
		if !used {
			continue
		}
		fmt.Fprintf(b, "static %s: &[(u32, u32)] = &[\n", name)
		for _, r := range ranges[name] {
			fmt.Fprintf(b, "(0x%X, 0x%X),\n", r[0], r[1])
		}
		fmt.Fprintf(b, "];\n\n")
	}

	fmt.Fprintf(b, `/// A table of code points.
#[derive(Clone, Copy, Debug)]
pub enum Table {
    /// The code points in a set of [`+"`GC_NAMES`"+`] (bit i for the i-th).
    Categories(u64),
    /// The code points in a script, an index in [`+"`SCRIPT_NAMES`"+`].
    Script(u8),
    /// Explicit ranges, sorted and disjoint.
    Ranges(&'static [(u32, u32)]),
}

/// For each name Go's `+"`\\p{...}`"+` accepts (canonicalized as Go's
/// `+"`regexp/syntax`"+` does), what Go's `+"`unicodeTable`"+` returns: the table,
/// whether case folding adds the table's case-fold orbits (Go's fold table
/// is exactly those), and whether to negate.  Sorted by name.
pub static UNICODE_CLASSES: &[(&str, Table, bool, bool)] = &[
`)
	ref := func(t *tableRef) string {
		switch {
		case t == nil:
			return "None"
		case t.ranges != "":
			return "Some(Table::Ranges(" + t.ranges + "))"
		case t.script != 0:
			return fmt.Sprintf("Some(Table::Script(%d))", t.script-1)
		default:
			return fmt.Sprintf("Some(Table::Categories(0x%X))", t.gc)
		}
	}
	for _, name := range names {
		e := entries[name]
		tab := strings.TrimSuffix(strings.TrimPrefix(ref(e.tab), "Some("), ")")
		fmt.Fprintf(b, "(%q, %s, %v, %v),\n", name, tab, e.fold != nil, e.negate)
	}
	fmt.Fprintf(b, "];\n")
}

func writeRuns(b *bytes.Buffer, name string, val func(int) int) {
	fmt.Fprintf(b, "pub static %s: &[u32] = &[\n", name)
	prev := -1
	for r := 0; r <= maxRune; r++ {
		if v := val(r); v != prev {
			fmt.Fprintf(b, "0x%X,", r<<8|v)
			prev = v
		}
	}
	fmt.Fprintf(b, "\n];\n\n")
}

// closure is c with the case-fold orbit (unicode.SimpleFold) of each of
// its code points.
func closure(c class) class {
	out := slices.Clone(c)
	for _, rg := range c {
		for r := rg[0]; r <= rg[1]; r++ {
			for f := unicode.SimpleFold(r); f != r; f = unicode.SimpleFold(f) {
				out = append(out, [2]rune{f, f})
			}
		}
	}
	return clean(out)
}

// parsedClass is the class regexp/syntax parses expr into.
func parsedClass(expr string) class {
	re, err := syntax.Parse(expr, syntax.Perl)
	if err != nil {
		fatal("%s: %v", expr, err)
	}
	var c class
	switch re.Op {
	case syntax.OpCharClass:
		for i := 0; i < len(re.Rune); i += 2 {
			c = append(c, [2]rune{re.Rune[i], re.Rune[i+1]})
		}
	case syntax.OpAnyChar:
		c = class{{0, maxRune}}
	case syntax.OpLiteral:
		r := re.Rune[0]
		c = class{{r, r}}
		if re.Flags&syntax.FoldCase != 0 {
			for f := unicode.SimpleFold(r); f != r; f = unicode.SimpleFold(f) {
				c = append(c, [2]rune{f, f})
			}
		}
	case syntax.OpNoMatch:
	default:
		fatal("%s: unexpected op %v", expr, re.Op)
	}
	return clean(c)
}

// canonicalName is regexp/syntax's canonicalName.
func canonicalName(name string) string {
	var b []byte
	first := true
	for i := range len(name) {
		c := name[i]
		switch {
		case c == '_' || c == '-' || c == ' ':
			continue
		case first:
			if 'a' <= c && c <= 'z' {
				c -= 'a' - 'A'
			}
			first = false
		default:
			if 'A' <= c && c <= 'Z' {
				c += 'a' - 'A'
			}
		}
		b = append(b, c)
	}
	return string(b)
}
