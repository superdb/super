package order

import (
	"fmt"
	"slices"
	"strings"

	"github.com/superdb/super/pkg/field"
)

type SortKey struct {
	Order Which      `json:"order" super:"order"`
	Path  field.Path `json:"key" super:"path"`
}

func NewSortKey(order Which, key field.Path) SortKey {
	return SortKey{order, key}
}

func (s SortKey) Equal(to SortKey) bool {
	return s.Order == to.Order && s.Path.Equal(to.Path)
}

func (s SortKey) String() string {
	return fmt.Sprintf("%s:%s", s.Path, s.Order)
}

type SortKeys []SortKey

func (s SortKeys) Primary() (SortKey, bool) {
	if len(s) == 0 {
		return SortKey{}, false
	}
	return s[0], true
}

func (s SortKeys) IsNil() bool { return len(s) == 0 }

func (s SortKeys) Equal(to SortKeys) bool {
	return slices.EqualFunc(s, to, func(a, b SortKey) bool {
		return a.Equal(b)
	})
}

// ParseSortKeys parses a comma-separated list of sort keys, primary key first,
// where each key is a dotted field path with an optional ":asc" or ":desc"
// suffix (ascending if omitted), e.g., "ts:desc,id".
func ParseSortKeys(s string) (SortKeys, error) {
	if s == "" {
		return nil, nil
	}
	var sortKeys []SortKey
	for _, part := range strings.Split(s, ",") {
		which := Asc
		key, suffix, ok := strings.Cut(part, ":")
		if ok {
			if strings.Contains(suffix, ":") {
				return nil, fmt.Errorf("only one order allowed for sort key %q", part)
			}
			var err error
			if which, err = Parse(suffix); err != nil {
				return nil, err
			}
		}
		if key == "" {
			return nil, fmt.Errorf("missing field in sort key %q", s)
		}
		path := field.Dotted(key)
		if len(path) == 1 && path[0] == "this" {
			path = nil
		}
		sortKeys = append(sortKeys, NewSortKey(which, path))
	}
	return sortKeys, nil
}
