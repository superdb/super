package tables

import (
	"errors"
	"fmt"
	"sort"
	"strings"
	"uuid"
)

var (
	ErrInvalidName = errors.New("invalid table name")
	// Errors wrapping ErrFolderConflict never wrap ErrExists so that
	// "create table if not exists" fails when a folder has the name.
	ErrFolderConflict = errors.New("table and folder names conflict")
)

// ValidateName checks the rules for a new table name.  A name is a sequence
// of "/"-separated segments, where each segment but the last names a folder.
func ValidateName(name string) error {
	var reason string
	switch {
	case name == "":
		return fmt.Errorf("%w: name is empty", ErrInvalidName)
	case name == "HEAD":
		reason = "name is reserved"
	case strings.HasPrefix(name, "/"):
		reason = "name begins with /"
	case strings.HasSuffix(name, "/"):
		reason = "name ends with /"
	default:
		reason = checkSegments(name)
	}
	if reason != "" {
		return fmt.Errorf("%w %q: %s", ErrInvalidName, name, reason)
	}
	return nil
}

func checkSegments(name string) string {
	for seg := range strings.SplitSeq(name, "/") {
		switch seg {
		case "":
			return "name contains an empty segment (//)"
		case ".", "..":
			return fmt.Sprintf("name contains a %q segment", seg)
		}
	}
	return ""
}

// CheckFolderConflict returns an error if name, as the name of a new table
// (self is uuid.Nil()) or the new name of the table with ID self, would make a
// table and a folder share a name.  The table with ID self is ignored, so a
// table named "foo" may be renamed to "foo/bar".  An existing table with the
// same name is not a conflict here; callers check for that with ErrExists.
func CheckFolderConflict(configs []Config, name string, self uuid.UUID) error {
	var parent, child string
	for _, c := range configs {
		if self != uuid.Nil() && c.ID == self {
			continue
		}
		if strings.HasPrefix(name, c.Name+"/") && (parent == "" || c.Name < parent) {
			parent = c.Name
		}
		if strings.HasPrefix(c.Name, name+"/") && (child == "" || c.Name < child) {
			child = c.Name
		}
	}
	if parent != "" {
		return fmt.Errorf("%s: %w: %q is a table so it cannot also be a folder", name, ErrFolderConflict, parent)
	}
	if child != "" {
		return fmt.Errorf("%s: %w: %q is a folder (it contains table %q)", name, ErrFolderConflict, name+"/", child)
	}
	return nil
}

// InFolder returns the configs whose names are in folder or any folder
// beneath it, sorted by name.  A trailing "/" on folder is optional.
func InFolder(configs []Config, folder string) []Config {
	folder = strings.TrimSuffix(folder, "/")
	if folder == "" {
		return nil
	}
	prefix := folder + "/"
	var out []Config
	for _, c := range configs {
		if len(c.Name) > len(prefix) && strings.HasPrefix(c.Name, prefix) {
			out = append(out, c)
		}
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Name < out[j].Name })
	return out
}
