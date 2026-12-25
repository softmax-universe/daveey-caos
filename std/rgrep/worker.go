// rgrep greps a whole tree in ONE job.
//
// The result is a SPARSE tree of the same shape as `--in`: only matching files
// appear, each holding its matches as `linenum:line` lines, and a directory
// without a match is absent. An `--in` that is a single file is the file-scoped
// grep: the result is the matches blob itself. A source tree (a commit) is
// searched as its code, both as `--in` and inside it. Binary files (a NUL in the
// first 8KB) and symlinks are skipped, like grep -I.
//
// ONE JOB, not one per directory: do not split it back over tree-map. A grep is
// a few milliseconds of work per directory, and a job costs more than that to
// queue, so the split made a new pattern over a repository of 331 directories
// 839 jobs. It paid only when the SAME pattern came again after a small edit,
// and even then one job was as fast.
package main

import (
	"bytes"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"strings"

	"caos/w"
)

func main() {
	w.Main(func() {
		pattern := w.Read("/cas/args/pattern")
		re, err := regexp.Compile(pattern)
		w.True(err == nil, "invalid pattern %q: %v (the caller validates)", pattern, err)

		s := search{re: re}
		root := s.fetch("/cas/args/in")
		if !w.Check(os.Lstat(root)).IsDir() {
			found, _ := matches(re, w.Check(os.ReadFile(root)))
			w.Must(os.WriteFile("/tmp/matches", []byte(found), 0o644))
			w.Put("/tmp/matches", "/cas/out")
			return
		}

		const out = "/tmp/rgrep-out"
		w.Must(os.RemoveAll(out))
		w.Must(os.MkdirAll(out, 0o755))
		s.dir(root, out)
		w.Put(out, "/cas/out")
	})
}

type search struct {
	re *regexp.Regexp
	// fetched counts the trees loaded, to name the next one.
	fetched int
}

// fetch loads all of the object at path, a commit as its code tree, and says
// where it is.
func (s *search) fetch(path string) string {
	root := fmt.Sprintf("/cas/rgrep-root-%d", s.fetched)
	s.fetched++
	w.Caos("resolve", w.Hash(path), ".", root)
	w.GetAll(root)
	return root
}

// dir writes the matches of the files under `in` to the same paths under `out`.
func (s *search) dir(in, out string) {
	for _, e := range w.Check(os.ReadDir(in)) {
		from, to := filepath.Join(in, e.Name()), filepath.Join(out, e.Name())
		if e.Type()&os.ModeSymlink != 0 {
			continue
		}
		if e.IsDir() {
			s.dir(from, to)
			continue
		}
		data := w.Check(os.ReadFile(from))
		// A source tree inside the tree is loaded as a file with its raw commit.
		// Only a file that looks like one is asked about, since asking is a process.
		if rawCommit.Match(data) && w.Caos("kind", from) == "commit" {
			s.dir(s.fetch(from), to)
			continue
		}
		if found, ok := matches(s.re, data); ok {
			w.Must(os.MkdirAll(out, 0o755))
			w.Must(os.WriteFile(to, []byte(found), 0o644))
		}
	}
}

var rawCommit = regexp.MustCompile(`\Atree [0-9a-f]{40}\n`)

// matches is the file's matching lines as `linenum:line`, and whether there
// were any; a binary file has none.
func matches(re *regexp.Regexp, data []byte) (string, bool) {
	if bytes.IndexByte(data[:min(len(data), 8192)], 0) >= 0 {
		return "", false
	}
	lines := strings.Split(string(data), "\n")
	if n := len(lines); lines[n-1] == "" {
		lines = lines[:n-1] // text ending in a newline has no further line
	}
	var found strings.Builder
	for i, line := range lines {
		if line = strings.TrimSuffix(line, "\r"); re.MatchString(line) {
			fmt.Fprintf(&found, "%d:%s\n", i+1, line)
		}
	}
	return found.String(), found.Len() > 0
}
