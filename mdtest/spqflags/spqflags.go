// Package spqflags defines the super command-line flags that an mdtest-spq
// example may give in its info string.  mdtest runs the example with these
// flags, and the docs playground runs it in the browser with the same flags
// and shows them to the reader.
//
// Every example runs with the defaults, "-static" and "-s", unless its info
// string gives another flag of the same kind, e.g., "-dynamic" or "-S".  A
// flag that matches a default isn't allowed, so the flags an example gives
// are exactly the ways in which it runs differently from other examples.
package spqflags

import (
	"fmt"
	"slices"
	"strings"
)

type kind struct {
	name  string
	def   string // Default flag, or "" if the flag is off by default
	flags []string
}

var kinds = []kind{
	{"type checking", "-static", []string{"-static", "-dynamic"}},
	{"output format", "-s", []string{"-s", "-S", "-j", "-J", "-f=csv", "-f=line", "-f=tsv"}},
	{"super values", "", []string{"-superfused"}},
}

// Defaults are the flags with which every example runs unless overridden.
var Defaults = []string{"-static", "-s"}

// IsFlag reports whether word, from an mdtest-spq info string, is a flag.
func IsFlag(word string) bool {
	return strings.HasPrefix(word, "-")
}

// Args returns the super command-line flags for an example whose info string
// gives flags.  The result has one flag of each kind with a default, either
// the default or the flag given in its place, followed by any other flags.
func Args(flags []string) ([]string, error) {
	given := make([]string, len(kinds))
	for _, f := range flags {
		k := slices.IndexFunc(kinds, func(k kind) bool {
			return slices.Contains(k.flags, f)
		})
		if k < 0 {
			return nil, fmt.Errorf("unsupported flag %q (supported flags are %s)", f, supported())
		}
		if f == kinds[k].def {
			return nil, fmt.Errorf("flag %q is the default and should be omitted", f)
		}
		if given[k] != "" {
			return nil, fmt.Errorf("flags %q and %q cannot both be given (each sets the %s)", given[k], f, kinds[k].name)
		}
		given[k] = f
	}
	var args []string
	for k, f := range given {
		if f == "" {
			f = kinds[k].def
		}
		if f != "" {
			args = append(args, f)
		}
	}
	return args, nil
}

func supported() string {
	var s []string
	for _, k := range kinds {
		for _, f := range k.flags {
			if f != k.def {
				s = append(s, f)
			}
		}
	}
	return strings.Join(s, ", ")
}
