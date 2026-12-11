package tables

import (
	"errors"
	"testing"
	"uuid"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestValidateName(t *testing.T) {
	for _, name := range []string{"a", "a/b", "a/b/c", "a.b", "...", "a/.b", "a b/c", "HEADS", "a/HEAD", "it's", "01a119bb-45ea-7d50-999a-d46d8e4acb64"} {
		assert.NoError(t, ValidateName(name), name)
	}
	for _, name := range []string{"", "HEAD", "/", "/a", "a/", "a//b", "//", ".", "..", "./a", "a/.", "a/../b"} {
		err := ValidateName(name)
		assert.ErrorIs(t, err, ErrInvalidName, name)
	}
	assert.EqualError(t, ValidateName("a//b"), `invalid table name "a//b": name contains an empty segment (//)`)
}

func TestCheckFolderConflict(t *testing.T) {
	foo := Config{Name: "foo", ID: uuid.New()}
	ab := Config{Name: "a/b", ID: uuid.New()}
	legacy := Config{Name: "x//y", ID: uuid.New()}
	configs := []Config{foo, ab, legacy}
	for _, c := range []struct {
		name string
		self uuid.UUID
		err  string
	}{
		{"bar", uuid.Nil(), ""},
		{"foo", uuid.Nil(), ""}, // ErrExists is checked elsewhere.
		{"foo2", uuid.Nil(), ""},
		{"fo", uuid.Nil(), ""},
		{"a/c", uuid.Nil(), ""},
		{"ab", uuid.Nil(), ""},
		{"foo/bar", uuid.Nil(), `foo/bar: table and folder names conflict: "foo" is a table so it cannot also be a folder`},
		{"foo/bar/baz", uuid.Nil(), `foo/bar/baz: table and folder names conflict: "foo" is a table so it cannot also be a folder`},
		{"a", uuid.Nil(), `a: table and folder names conflict: "a/" is a folder (it contains table "a/b")`},
		{"a/b/c", uuid.Nil(), `a/b/c: table and folder names conflict: "a/b" is a table so it cannot also be a folder`},
		{"x", uuid.Nil(), `x: table and folder names conflict: "x/" is a folder (it contains table "x//y")`},
		// A table may move into a folder named after itself and back.
		{"foo/bar", foo.ID, ""},
		{"a", ab.ID, ""},
		{"a/b/c", ab.ID, ""},
	} {
		err := CheckFolderConflict(configs, c.name, c.self)
		if c.err == "" {
			assert.NoError(t, err, c.name)
			continue
		}
		assert.EqualError(t, err, c.err, c.name)
		assert.ErrorIs(t, err, ErrFolderConflict, c.name)
		assert.False(t, errors.Is(err, ErrExists), c.name)
	}
}

func TestCheckFolderConflictReportsShortest(t *testing.T) {
	// Legacy databases may already contain both a table and a folder with
	// the same name.
	configs := []Config{{Name: "a/b/c"}, {Name: "a/b"}, {Name: "a"}, {Name: "x/z"}, {Name: "x/y"}}
	assert.EqualError(t, CheckFolderConflict(configs, "a/b/c/d", uuid.Nil()), `a/b/c/d: table and folder names conflict: "a" is a table so it cannot also be a folder`)
	assert.EqualError(t, CheckFolderConflict(configs, "x", uuid.Nil()), `x: table and folder names conflict: "x/" is a folder (it contains table "x/y")`)
}

func TestInFolder(t *testing.T) {
	configs := []*Config{{Name: "n/z"}, {Name: "n2"}, {Name: "n"}, {Name: "n/a/b"}, {Name: "n/a"}, {Name: "m/n/x"}}
	names := func(cs []*Config) []string {
		var out []string
		for _, c := range cs {
			out = append(out, c.Name)
		}
		return out
	}
	require.Equal(t, []string{"n/a", "n/a/b", "n/z"}, names(InFolder(configs, "n")))
	require.Equal(t, []string{"n/a", "n/a/b", "n/z"}, names(InFolder(configs, "n/")))
	require.Equal(t, []string{"n/a/b"}, names(InFolder(configs, "n/a")))
	require.Empty(t, InFolder(configs, "n2"))
	require.Empty(t, InFolder(configs, "m/n/x"))
	// A table named "z/" predates the name rules and is not in folder "z/".
	require.Empty(t, InFolder([]*Config{{Name: "z/"}}, "z/"))
	// Neither is a table named "/a" in a folder with an empty name.
	require.Empty(t, InFolder([]*Config{{Name: "/a"}}, "/"))
	require.Empty(t, InFolder([]*Config{{Name: "/a"}}, ""))
}
