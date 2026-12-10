package srcfiles

import (
	"os"
	"sort"
	"unicode"
)

type Input interface {
	Load() (string, error)
}

// PlainInput is source text.  Name, if not empty, names its source (e.g.,
// a file that was read by the caller) in error messages.
type PlainInput struct {
	Name string
	Text string
}

func (p *PlainInput) Load() (string, error) {
	return p.Text, nil
}

type FileInput struct {
	Name string
}

func (f *FileInput) Load() (string, error) {
	b, err := os.ReadFile(f.Name)
	return string(b), err
}

type List struct {
	Text   string
	Files  []File
	errors ErrorList
}

func (l *List) AddError(msg string, pos, end int) {
	l.errors.Append(l, msg, pos, end)
}

func (l *List) Error() error {
	if len(l.errors) == 0 {
		return nil
	}
	return l.errors
}

func (l *List) FileOf(pos int) File {
	i := sort.Search(len(l.Files), func(i int) bool { return l.Files[i].start > pos }) - 1
	return l.Files[i]
}

// Concat reads in the indicated files and concatenates their content with
// newlines appending the final query text.
func Concat(inputs []Input) (*List, error) {
	l := &List{}
	for _, input := range inputs {
		// Empty string is the unnamed query text while
		// the included files all have names.
		var name string
		switch input := input.(type) {
		case *PlainInput:
			name = input.Name
		case *FileInput:
			name = input.Name
		default:
			continue
		}
		text, err := input.Load()
		if err != nil {
			return nil, err
		}
		l.Append(name, text)
	}
	return l, nil
}

// Append appends text, the source of the named file, to l, separating it
// from the preceding text with a newline if needed, and returns the offset
// of text in l.Text.  Empty text is skipped.
func (l *List) Append(name, text string) int {
	if text == "" {
		return len(l.Text)
	}
	if l.Text != "" && !unicode.IsSpace(rune(l.Text[len(l.Text)-1])) {
		l.Text += "\n"
	}
	start := len(l.Text)
	l.Files = append(l.Files, newFile(name, start, []byte(text)))
	l.Text += text
	return start
}

func Plain(src string) []Input {
	return []Input{&PlainInput{Text: src}}
}
