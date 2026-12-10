package packages

import (
	"fmt"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"strings"
)

type SourceKind int

const (
	Local SourceKind = iota
	GitHub
	Gist
)

// Source is a location from which a package can be fetched.
type Source struct {
	Kind SourceKind
	// Path is the absolute path of a local package directory.
	Path string
	// Owner, Repo, and Subdir locate a package in a GitHub repository,
	// where Subdir is slash-separated and may be empty.
	Owner  string
	Repo   string
	Subdir string
	// GistID identifies a GitHub Gist.
	GistID string
	// Ref is a GitHub branch, tag, or commit or a Gist revision.  If empty,
	// the default branch or latest revision is fetched.
	Ref string
}

var (
	ghNameRE = regexp.MustCompile(`^[A-Za-z0-9_.-]+$`)
	gistIDRE = regexp.MustCompile(`^[0-9a-fA-F]+$`)
)

// IsLocalSource reports whether s is a local path rather than a remote
// source.  Local paths must be absolute or begin with ".", "..", or "~" so
// that they aren't confused with remote sources like github.com/owner/repo.
func IsLocalSource(s string) bool {
	return s == "." || s == ".." || s == "~" ||
		strings.HasPrefix(s, "./") || strings.HasPrefix(s, "../") || strings.HasPrefix(s, "~/") ||
		filepath.IsAbs(s) ||
		(filepath.Separator == '\\' && (strings.HasPrefix(s, `.\`) || strings.HasPrefix(s, `..\`)))
}

// ParseSource parses a package source:
//
//	/abs/path, ./rel/path, ../rel/path, ~/path   local directory
//	github.com/owner/repo[/subdir][@ref]         GitHub repository
//	github.com/owner/repo/tree/ref[/subdir]      GitHub URL from a browser
//	gist.github.com/[user/]id[@rev]              GitHub Gist
//
// Remote sources may begin with https://.
func ParseSource(s string) (*Source, error) {
	if IsLocalSource(s) {
		p := s
		if p == "~" || strings.HasPrefix(p, "~/") {
			home, err := os.UserHomeDir()
			if err != nil {
				return nil, err
			}
			p = filepath.Join(home, p[1:])
		}
		abs, err := filepath.Abs(p)
		if err != nil {
			return nil, err
		}
		return &Source{Kind: Local, Path: abs}, nil
	}
	rest := strings.TrimPrefix(strings.TrimPrefix(s, "https://"), "http://")
	rest = strings.TrimSuffix(rest, "/")
	host, rest, _ := strings.Cut(rest, "/")
	switch strings.ToLower(host) {
	case "github.com", "www.github.com":
		return parseGitHub(s, rest)
	case "gist.github.com":
		return parseGist(s, rest)
	}
	return nil, fmt.Errorf("unrecognized package source %q (a local path must begin with /, ./, ../, or ~)", s)
}

func parseGitHub(orig, rest string) (*Source, error) {
	rest, ref, hasRef := strings.Cut(rest, "@")
	if hasRef && ref == "" {
		return nil, fmt.Errorf("package source %q is missing a ref after @", orig)
	}
	parts := strings.Split(rest, "/")
	if len(parts) < 2 || !ghNameRE.MatchString(parts[0]) || !ghNameRE.MatchString(parts[1]) {
		return nil, fmt.Errorf("package source %q must name a GitHub repository as github.com/owner/repo", orig)
	}
	src := &Source{Kind: GitHub, Owner: parts[0], Repo: strings.TrimSuffix(parts[1], ".git"), Ref: ref}
	sub := parts[2:]
	if len(sub) >= 2 && sub[0] == "tree" && !hasRef {
		// The tree URLs of GitHub's web pages put the ref (assumed here
		// to contain no slash) before the subdirectory.
		src.Ref = sub[1]
		sub = sub[2:]
	}
	if len(sub) > 0 {
		src.Subdir = strings.Join(sub, "/")
		if !localSlashPath(src.Subdir) {
			return nil, fmt.Errorf("package source %q has an invalid subdirectory", orig)
		}
	}
	return src, nil
}

func parseGist(orig, rest string) (*Source, error) {
	rest, rev, hasRev := strings.Cut(rest, "@")
	if hasRev && rev == "" {
		return nil, fmt.Errorf("package source %q is missing a revision after @", orig)
	}
	parts := strings.Split(rest, "/")
	if len(parts) > 2 {
		return nil, fmt.Errorf("package source %q must name a Gist as gist.github.com/[user/]id", orig)
	}
	id := parts[len(parts)-1]
	if !gistIDRE.MatchString(id) || (hasRev && !gistIDRE.MatchString(rev)) {
		return nil, fmt.Errorf("package source %q must name a Gist as gist.github.com/[user/]id", orig)
	}
	return &Source{Kind: Gist, GistID: id, Ref: rev}, nil
}

// String returns the canonical form of s, which ParseSource parses into s.
func (s *Source) String() string {
	var out string
	switch s.Kind {
	case Local:
		return s.Path
	case GitHub:
		out = path.Join("github.com", s.Owner, s.Repo, s.Subdir)
	case Gist:
		out = "gist.github.com/" + s.GistID
	}
	if s.Ref != "" {
		out += "@" + s.Ref
	}
	return out
}
