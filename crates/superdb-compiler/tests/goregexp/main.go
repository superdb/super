// Command goregexpdump reads regular expressions, one per line, and for
// each prints Go's syntax.Parse(pattern, syntax.Perl) simplified tree, or
// the code of Go's error, a tab, and the pattern.  tests/goregexp.rs
// compares it with superdb_compiler::goregexp::dump.
package main

import (
	"bufio"
	"fmt"
	"os"
	"regexp/syntax"
	"strings"
)

func main() {
	in := bufio.NewScanner(os.Stdin)
	in.Buffer(nil, 1<<24)
	out := bufio.NewWriter(os.Stdout)
	defer out.Flush()
	for in.Scan() {
		pattern := in.Text()
		fmt.Fprintf(out, "%s\t%s\n", dump(pattern), pattern)
	}
}

func dump(pattern string) string {
	re, err := syntax.Parse(pattern, syntax.Perl)
	if err != nil {
		return "err " + string(err.(*syntax.Error).Code)
	}
	var b strings.Builder
	dumpRegexp(&b, re.Simplify())
	return b.String()
}

func dumpRegexp(b *strings.Builder, re *syntax.Regexp) {
	fmt.Fprintf(b, "%d/%x", re.Op, uint16(re.Flags))
	switch re.Op {
	case syntax.OpLiteral, syntax.OpCharClass:
		fmt.Fprintf(b, "%v", re.Rune)
	case syntax.OpRepeat:
		fmt.Fprintf(b, "{%d,%d}", re.Min, re.Max)
	case syntax.OpCapture:
		fmt.Fprintf(b, "<%d,%s>", re.Cap, re.Name)
	}
	if len(re.Sub) > 0 {
		b.WriteString("(")
		for i, sub := range re.Sub {
			if i > 0 {
				b.WriteString(",")
			}
			dumpRegexp(b, sub)
		}
		b.WriteString(")")
	}
}
