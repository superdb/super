package packages

import (
	"archive/tar"
	"cmp"
	"compress/gzip"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path"
	"path/filepath"
	"strings"
)

const (
	// DefaultGitHubAPI is the base URL of the GitHub REST API.
	DefaultGitHubAPI = "https://api.github.com"
	maxFetchFiles    = 10000
)

// maxFetchBytes bounds the size of a downloaded archive and of the files
// extracted from it.  It's a variable so tests can lower it.
var maxFetchBytes int64 = 64 << 20

// Fetcher downloads packages from GitHub with its REST API.
type Fetcher struct {
	Client *http.Client
	// APIURL is the base URL of the GitHub API.  If empty,
	// DefaultGitHubAPI is used.
	APIURL string
	// Token, if not empty, authenticates requests (e.g., to read a
	// private repository or to raise GitHub's rate limit).
	Token string
}

// NewFetcher returns a Fetcher authenticated by $GITHUB_TOKEN, if set.
func NewFetcher() *Fetcher {
	return &Fetcher{Token: os.Getenv("GITHUB_TOKEN")}
}

// Fetch writes the files of the remote package at src into the directory
// dst, which must exist, and returns the commit or revision fetched.
func (f *Fetcher) Fetch(ctx context.Context, src *Source, dst string) (string, error) {
	switch src.Kind {
	case GitHub:
		return f.fetchGitHub(ctx, src, dst)
	case Gist:
		return f.fetchGist(ctx, src, dst)
	}
	return "", fmt.Errorf("%s is not a remote package source", src)
}

func (f *Fetcher) apiBase() string {
	return strings.TrimSuffix(cmp.Or(f.APIURL, DefaultGitHubAPI), "/") + "/"
}

func (f *Fetcher) apiURL(elems ...string) string {
	for i, e := range elems {
		elems[i] = url.PathEscape(e)
	}
	return f.apiBase() + strings.Join(elems, "/")
}

func (f *Fetcher) get(ctx context.Context, u, accept string) (*http.Response, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, u, nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("Accept", accept)
	req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
	// The token is sent only to the API and not, e.g., to the URL of
	// a truncated Gist file.
	if f.Token != "" && strings.HasPrefix(u, f.apiBase()) {
		req.Header.Set("Authorization", "Bearer "+f.Token)
	}
	client := f.Client
	if client == nil {
		client = http.DefaultClient
	}
	resp, err := client.Do(req)
	if err != nil {
		return nil, err
	}
	if resp.StatusCode != http.StatusOK {
		defer resp.Body.Close()
		msg, _ := io.ReadAll(io.LimitReader(resp.Body, 1024))
		var body struct {
			Message string `json:"message"`
		}
		if json.Unmarshal(msg, &body) == nil && body.Message != "" {
			return nil, fmt.Errorf("GET %s: %s: %s", u, resp.Status, body.Message)
		}
		return nil, fmt.Errorf("GET %s: %s", u, resp.Status)
	}
	return resp, nil
}

func readAllLimited(r io.Reader) ([]byte, error) {
	return io.ReadAll(&limitedReader{r: r, n: maxFetchBytes})
}

// limitedReader reads from r and fails once it has read more than n bytes.
type limitedReader struct {
	r io.Reader
	n int64
}

func (l *limitedReader) Read(p []byte) (int, error) {
	if l.n < 0 {
		return 0, errDownloadTooBig()
	}
	n, err := l.r.Read(p)
	if l.n -= int64(n); l.n < 0 {
		return n, errDownloadTooBig()
	}
	return n, err
}

func errDownloadTooBig() error {
	return fmt.Errorf("download exceeds %d bytes", maxFetchBytes)
}

func (f *Fetcher) fetchGitHub(ctx context.Context, src *Source, dst string) (string, error) {
	ref := src.Ref
	if ref == "" {
		ref = "HEAD"
	}
	resp, err := f.get(ctx, f.apiURL("repos", src.Owner, src.Repo, "commits", ref), "application/vnd.github.sha")
	if err != nil {
		return "", err
	}
	b, err := io.ReadAll(io.LimitReader(resp.Body, 1024))
	resp.Body.Close()
	if err != nil {
		return "", err
	}
	sha := strings.TrimSpace(string(b))
	if !gistIDRE.MatchString(sha) {
		return "", fmt.Errorf("unexpected commit SHA %q for %s", sha, src)
	}
	resp, err = f.get(ctx, f.apiURL("repos", src.Owner, src.Repo, "tarball", sha), "application/vnd.github+json")
	if err != nil {
		return "", err
	}
	defer resp.Body.Close()
	if err := extractTarball(resp.Body, src.Subdir, dst); err != nil {
		return "", fmt.Errorf("%s: %w", src, err)
	}
	return sha, nil
}

// extractTarball writes the regular files under subdir of the top-level
// directory of the gzipped tar archive r into dst.  Other kinds of files,
// such as symbolic links, are skipped.
func extractTarball(r io.Reader, subdir, dst string) error {
	gz, err := gzip.NewReader(&limitedReader{r: r, n: maxFetchBytes})
	if err != nil {
		return err
	}
	tr := tar.NewReader(gz)
	var nfiles int
	var total int64
	for {
		hdr, err := tr.Next()
		if err == io.EOF {
			break
		}
		if err != nil {
			return err
		}
		if hdr.Typeflag != tar.TypeReg {
			continue
		}
		full := path.Clean(hdr.Name)
		if !localSlashPath(full) {
			return fmt.Errorf("archive has invalid file name %q", hdr.Name)
		}
		// Strip the top-level directory (e.g., owner-repo-sha).
		_, name, ok := strings.Cut(full, "/")
		if !ok {
			continue
		}
		if subdir != "" {
			var found bool
			if name, found = strings.CutPrefix(name, subdir+"/"); !found {
				continue
			}
		}
		if !localSlashPath(name) {
			return fmt.Errorf("archive has invalid file name %q", hdr.Name)
		}
		if nfiles++; nfiles > maxFetchFiles {
			return fmt.Errorf("archive has more than %d files", maxFetchFiles)
		}
		if total += hdr.Size; total > maxFetchBytes {
			return fmt.Errorf("archive exceeds %d bytes", maxFetchBytes)
		}
		if err := writeFile(filepath.Join(dst, filepath.FromSlash(name)), io.LimitReader(tr, hdr.Size)); err != nil {
			return err
		}
	}
	if nfiles == 0 {
		if subdir != "" {
			return fmt.Errorf("no files found in directory %s", subdir)
		}
		return errors.New("no files found")
	}
	return nil
}

func writeFile(name string, r io.Reader) error {
	if err := os.MkdirAll(filepath.Dir(name), 0o755); err != nil {
		return err
	}
	f, err := os.OpenFile(name, os.O_WRONLY|os.O_CREATE|os.O_TRUNC, 0o644)
	if err != nil {
		return err
	}
	_, err = io.Copy(f, r)
	if closeErr := f.Close(); err == nil {
		err = closeErr
	}
	return err
}

type gist struct {
	Files map[string]struct {
		Filename  string `json:"filename"`
		Content   string `json:"content"`
		Truncated bool   `json:"truncated"`
		RawURL    string `json:"raw_url"`
	} `json:"files"`
	History []struct {
		Version string `json:"version"`
	} `json:"history"`
}

func (f *Fetcher) fetchGist(ctx context.Context, src *Source, dst string) (string, error) {
	elems := []string{"gists", src.GistID}
	if src.Ref != "" {
		elems = append(elems, src.Ref)
	}
	resp, err := f.get(ctx, f.apiURL(elems...), "application/vnd.github+json")
	if err != nil {
		return "", err
	}
	b, err := readAllLimited(resp.Body)
	resp.Body.Close()
	if err != nil {
		return "", err
	}
	var g gist
	if err := json.Unmarshal(b, &g); err != nil {
		return "", fmt.Errorf("%s: malformed response: %w", src, err)
	}
	rev := src.Ref
	if rev == "" && len(g.History) > 0 {
		rev = g.History[0].Version
	}
	if len(g.Files) > maxFetchFiles {
		return "", fmt.Errorf("%s has more than %d files", src, maxFetchFiles)
	}
	for key, file := range g.Files {
		name := cmp.Or(file.Filename, key)
		if strings.ContainsAny(name, `/\`) || !localSlashPath(name) {
			return "", fmt.Errorf("%s has invalid file name %q", src, name)
		}
		var r io.Reader = strings.NewReader(file.Content)
		if file.Truncated {
			resp, err := f.get(ctx, file.RawURL, "*/*")
			if err != nil {
				return "", err
			}
			b, err := readAllLimited(resp.Body)
			resp.Body.Close()
			if err != nil {
				return "", err
			}
			r = strings.NewReader(string(b))
		}
		if err := writeFile(filepath.Join(dst, name), r); err != nil {
			return "", err
		}
	}
	return rev, nil
}
