package exec_test

import (
	"strings"
	"testing"

	"github.com/stretchr/testify/require"
	"github.com/superdb/super"
	"github.com/superdb/super/compiler"
	"github.com/superdb/super/compiler/parser"
	"github.com/superdb/super/pkg/storage"
	"github.com/superdb/super/runtime"
	"github.com/superdb/super/runtime/exec"
	"github.com/superdb/super/sio"
	"github.com/superdb/super/sio/anyio"
	"github.com/superdb/super/vector"
)

// DefaultFormat is used only for a file whose format isn't given by
// ReaderOpts.Format, a from operator's format option, or its extension.
func TestDefaultFormat(t *testing.T) {
	// a.sup is valid SUP but not JSON, and b has no extension.
	files := map[string]string{"a.sup": "{a:1}", "b": `{"b":2}`}
	cases := []struct {
		name          string
		query         string
		scan          []string
		format        string
		defaultFormat string
		expected      string
		expectedErr   string
	}{
		{name: "no default", scan: []string{"b"}, expectedErr: "b: file format required"},
		{name: "default", scan: []string{"b"}, defaultFormat: "json", expected: "{b:2}\n"},
		{name: "extension", scan: []string{"a.sup", "b"}, defaultFormat: "json", expected: "{a:1}\n{b:2}\n"},
		{name: "format option", query: "from 'b' (format line)", defaultFormat: "json", expected: "\"{\\\"b\\\":2}\"\n"},
		{name: "ReaderOpts.Format", scan: []string{"a.sup", "b"}, format: "line", defaultFormat: "json", expected: "\"{a:1}\"\n\"{\\\"b\\\":2}\"\n"},
		{name: "computed path", query: "values 'b' | from f'{this}'", defaultFormat: "json", expected: "{b:2}\n"},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			engine := storage.NewInternalEngine()
			for name, data := range files {
				engine.AddBytes(fileURI(t, name), []byte(data))
			}
			ast, err := parser.ParseText(c.query)
			require.NoError(t, err)
			if c.scan != nil {
				var paths []string
				for _, name := range c.scan {
					paths = append(paths, fileURI(t, name))
				}
				ast.PrependFileScan(paths)
			}
			env := exec.NewEnvironment(engine, nil)
			env.ReaderOpts.Format = c.format
			env.DefaultFormat = c.defaultFormat
			out, err := runQuery(t, env, ast)
			if c.expectedErr != "" {
				require.ErrorContains(t, err, c.expectedErr)
				return
			}
			require.NoError(t, err)
			require.Equal(t, c.expected, out)
		})
	}
}

func fileURI(t *testing.T, name string) string {
	u, err := storage.ParseURI(name)
	require.NoError(t, err)
	return u.String()
}

func runQuery(t *testing.T, env *exec.Environment, ast *parser.AST) (string, error) {
	sctx := super.NewContext()
	q, err := compiler.NewCompilerWithEnv(env).NewQuery(runtime.NewContext(t.Context(), sctx), ast, 0)
	if err != nil {
		return "", err
	}
	defer q.Pull(true)
	var b strings.Builder
	w, err := anyio.NewWriter(sctx, sio.NopCloser(&b), anyio.WriterOpts{Format: "sup"})
	require.NoError(t, err)
	for {
		vec, err := q.Pull(false)
		if err != nil {
			return "", err
		}
		if vec == nil {
			break
		}
		if _, ok := vec.(*vector.Control); ok {
			continue
		}
		if vec, _ = vector.Unlabel(vec); vec != nil {
			require.NoError(t, w.Push(vec))
		}
	}
	require.NoError(t, w.Close())
	return b.String(), nil
}
