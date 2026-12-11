package packages

import (
	"cmp"
	"fmt"
	"strconv"
	"strings"
)

// ValidVersion reports whether v is a version of the form MAJOR.MINOR.PATCH,
// where each part is a decimal number without leading zeros.
func ValidVersion(v string) bool {
	parts, ok := parseParts(v)
	return ok && len(parts) == 3
}

// CompareVersions compares two valid versions numerically.
func CompareVersions(a, b string) int {
	pa, _ := parseParts(a)
	pb, _ := parseParts(b)
	for i := range min(len(pa), len(pb)) {
		if c := cmp.Compare(pa[i], pb[i]); c != 0 {
			return c
		}
	}
	return cmp.Compare(len(pa), len(pb))
}

func parseParts(v string) ([]int, bool) {
	if v == "" {
		return nil, false
	}
	var parts []int
	for s := range strings.SplitSeq(v, ".") {
		if s == "" || (len(s) > 1 && s[0] == '0') {
			return nil, false
		}
		n, err := strconv.Atoi(s)
		if err != nil || n < 0 || strings.ContainsAny(s, "+-") {
			return nil, false
		}
		parts = append(parts, n)
	}
	if len(parts) > 3 {
		return nil, false
	}
	return parts, true
}

// A Constraint selects versions by a prefix of MAJOR.MINOR.PATCH, e.g.,
// "1" selects 1.x.x, "1.2" selects 1.2.x, "1.2.3" selects only 1.2.3, and
// the empty constraint selects any version.
type Constraint struct {
	parts []int
}

func ParseConstraint(s string) (Constraint, error) {
	if s == "" {
		return Constraint{}, nil
	}
	parts, ok := parseParts(s)
	if !ok {
		return Constraint{}, fmt.Errorf("version %q must be of the form MAJOR, MAJOR.MINOR, or MAJOR.MINOR.PATCH", s)
	}
	return Constraint{parts}, nil
}

func (c Constraint) Match(version string) bool {
	parts, ok := parseParts(version)
	if !ok || len(parts) < len(c.parts) {
		return false
	}
	for i, p := range c.parts {
		if parts[i] != p {
			return false
		}
	}
	return true
}

func (c Constraint) String() string {
	s := make([]string, len(c.parts))
	for i, p := range c.parts {
		s[i] = strconv.Itoa(p)
	}
	return strings.Join(s, ".")
}

// ParseSpec parses a package reference of the form name or name@version,
// where version is a Constraint.
func ParseSpec(spec string) (string, Constraint, error) {
	name, version, _ := strings.Cut(spec, "@")
	if !ValidName(name) {
		return "", Constraint{}, invalidNameError(name)
	}
	if strings.HasSuffix(spec, "@") {
		return "", Constraint{}, fmt.Errorf("package reference %q is missing a version after @", spec)
	}
	c, err := ParseConstraint(version)
	return name, c, err
}
