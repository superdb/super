// Command gomatch reads a line of hex-encoded inputs separated by commas
// and then regular expressions, one per line, and for each prints what
// Go's regexp package makes of it: its regexp.Compile error, or, for each
// input, FindStringSubmatchIndex, FindAllStringIndex and ReplaceAllString
// with a template that expands groups.  tests/gomatch.rs compares it with
// superdb_regexp::Regexp.
package main

import (
	"bufio"
	"encoding/hex"
	"fmt"
	"os"
	"regexp"
	"strings"
)

// Template is the ReplaceAllString template: group 1, the group named n,
// and a malformed reference.
const Template = "<$1|${n}|$|$$>"

func main() {
	in := bufio.NewScanner(os.Stdin)
	in.Buffer(nil, 1<<24)
	out := bufio.NewWriter(os.Stdout)
	defer out.Flush()
	in.Scan()
	var inputs []string
	for _, h := range strings.Split(in.Text(), ",") {
		b, err := hex.DecodeString(h)
		if err != nil {
			panic(err)
		}
		inputs = append(inputs, string(b))
	}
	for in.Scan() {
		fmt.Fprintln(out, results(in.Text(), inputs))
	}
}

func results(pattern string, inputs []string) string {
	re, err := regexp.Compile(pattern)
	if err != nil {
		return "err " + err.Error()
	}
	var b strings.Builder
	fmt.Fprintf(&b, "%d", re.NumSubexp())
	for _, s := range inputs {
		fmt.Fprintf(&b, " | %v %v %v %s", re.MatchString(s), re.FindStringSubmatchIndex(s),
			re.FindAllStringIndex(s, -1), hex.EncodeToString([]byte(re.ReplaceAllString(s, Template))))
	}
	return b.String()
}
