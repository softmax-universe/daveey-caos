// tests/pack-dev-refs — a WORKER test: no client, no stack.
//
// Every push to the dev/test stack's repo pays for every loose ref: receive-pack
// advertises the list and `rev-list --not --all` opens each ref file
// (design/suite-speed/NOTES.md, finding 21: ~6,600 loose refs, 0.45s -> 0.3s
// per push once packed). dev/stack-up therefore runs stack/prune-dev-refs at
// bring-up and again, with --pack-only, while the suite runs.
//
// This runs that script over a scratch bare repo holding many loose refs and
// checks, for each mode, that `packed-refs` exists, that the refs it keeps are
// no longer loose files, and that every kept ref still resolves to its commit.
//
//   --alone      drops every ephemeral ref, packs what stays
//   --pack-only  drops nothing, packs everything (the periodic pass)
//
// (The no-flag mode drops by file mtime, which a fixture cannot age without
// touch(1) games; it ends in the same unconditional pack-refs.)
package main

import (
	"bytes"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"

	"caos/w"
)

// The bound `--stack` argument (see .caos-expr), and the script under test.
const (
	stackDir    = "/cas/args/stack"
	stackScript = stackDir + "/prune-dev-refs"
)

func run(dir, name string, args ...string) string {
	cmd := exec.Command(name, args...)
	cmd.Dir = dir
	// A worker container may have no HOME; git must not go looking for config
	// under a missing one, and nothing here needs any.
	cmd.Env = append(os.Environ(), "HOME=/tmp")
	var stdout, stderr bytes.Buffer
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	err := cmd.Run()
	w.True(err == nil, "%s %s: %v: %s", name, strings.Join(args, " "), err, strings.TrimSpace(stderr.String()))
	return strings.TrimRight(stdout.String(), "\n")
}

func git(repo string, args ...string) string {
	return run("/", "git", append([]string{"--git-dir=" + repo}, args...)...)
}

// looseRefFiles counts the files under refs/, which is what a loose ref is.
func looseRefFiles(repo string) int {
	n := 0
	w.Must(filepath.Walk(filepath.Join(repo, "refs"), func(p string, info os.FileInfo, err error) error {
		if err == nil && info.Mode().IsRegular() {
			n++
		}
		return err
	}))
	return n
}

// newRepo makes a bare repo with one commit and `n` loose refs in each of the
// namespaces the script treats differently; it returns the repo and the commit.
// kept: refs the script never drops (refs/caos/dev, refs/heads/caos-test/*).
func newRepo(name string, n int) (repo, commit string) {
	repo = "/tmp/" + name + ".git"
	w.Must(os.RemoveAll(repo))
	run("/", "git", "init", "-q", "--bare", "-b", "main", repo)
	tree := git(repo, "hash-object", "-t", "tree", "-w", "--stdin") // empty stdin: the empty tree
	cmd := exec.Command("git", "--git-dir="+repo, "-c", "user.name=caos", "-c", "user.email=dev@caos",
		"commit-tree", tree, "-m", "fixture")
	cmd.Env = append(os.Environ(), "HOME=/tmp", "GIT_AUTHOR_DATE=@0 +0000", "GIT_COMMITTER_DATE=@0 +0000")
	var out bytes.Buffer
	cmd.Stdout = &out
	w.Must(cmd.Run())
	commit = strings.TrimSpace(out.String())

	var updates strings.Builder
	add := func(ref string) { fmt.Fprintf(&updates, "create %s %s\n", ref, commit) }
	add("refs/caos/dev")
	add("refs/heads/caos-test/state")
	add("refs/heads/caos-test-workspace")
	for i := 0; i < n; i++ {
		add(fmt.Sprintf("refs/caos/res/%d", i))
		add(fmt.Sprintf("refs/caos/req/%d", i))
		add(fmt.Sprintf("refs/caos/v4/s%d/head", i))
		add(fmt.Sprintf("refs/heads/actors/%d", i))
	}
	cmdU := exec.Command("git", "--git-dir="+repo, "update-ref", "--stdin")
	cmdU.Env = append(os.Environ(), "HOME=/tmp")
	cmdU.Stdin = strings.NewReader(updates.String())
	var stderr bytes.Buffer
	cmdU.Stderr = &stderr
	w.True(cmdU.Run() == nil, "creating refs: %s", stderr.String())

	// update-ref --stdin may pack nothing, but make the premise explicit: the
	// refs are loose and there is no packed-refs, which is the state finding 21
	// measured.
	_, err := os.Stat(filepath.Join(repo, "packed-refs"))
	w.True(os.IsNotExist(err), "fixture %s already has packed-refs", name)
	w.True(looseRefFiles(repo) >= 4*n, "fixture %s has only %d loose refs", name, looseRefFiles(repo))
	return repo, commit
}

func prune(repo string, flags ...string) {
	args := append([]string{stackScript, repo}, flags...)
	run("/", "bash", args...)
}

// packed asserts the post-state every mode shares: packed-refs exists, no ref
// the script kept is still a loose file, and each of `want` resolves.
func packed(label, repo, commit string, want []string) {
	info, err := os.Stat(filepath.Join(repo, "packed-refs"))
	w.True(err == nil && info.Size() > 0, "%s: no packed-refs after the run", label)
	w.True(looseRefFiles(repo) == 0, "%s: %d ref(s) still loose after packing", label, looseRefFiles(repo))
	for _, ref := range want {
		w.True(git(repo, "rev-parse", "--verify", ref) == commit, "%s: %s does not resolve to %s", label, ref, commit)
	}
	fmt.Fprintf(os.Stderr, "  ok: %s: packed-refs holds %d ref(s), none loose\n", label,
		len(strings.Split(git(repo, "for-each-ref", "--format=%(refname)"), "\n")))
}

func main() {
	w.Main(func() {
		w.Step("the script is there")
		w.GetAll(stackDir)
		_, err := os.Stat(stackScript)
		w.True(err == nil, "stack/prune-dev-refs is not in the bound --stack tree")

		kept := []string{"refs/caos/dev", "refs/heads/caos-test/state", "refs/heads/caos-test-workspace"}

		w.Step("--alone: ephemeral refs dropped, the rest packed")
		repo, commit := newRepo("alone", 50)
		prune(repo, "--alone")
		packed("--alone", repo, commit, kept)
		w.True(git(repo, "for-each-ref", "--format=%(refname)") == strings.Join(sorted(kept), "\n"),
			"--alone: kept refs are not exactly %v", kept)

		w.Step("--pack-only: nothing dropped, everything packed")
		repo, commit = newRepo("packonly", 50)
		before := git(repo, "for-each-ref", "--format=%(refname) %(objectname)")
		prune(repo, "--pack-only")
		packed("--pack-only", repo, commit, kept)
		w.True(git(repo, "for-each-ref", "--format=%(refname) %(objectname)") == before,
			"--pack-only changed the ref set")

		w.Step("a second pass over a packed repo, with a new loose ref, packs it too")
		git(repo, "update-ref", "refs/caos/v4/late/head", commit)
		w.True(looseRefFiles(repo) == 1, "expected exactly the one new loose ref")
		prune(repo, "--pack-only")
		packed("--pack-only again", repo, commit, []string{"refs/caos/v4/late/head"})

		w.Report("pack-dev-refs: ALL PASS\n")
	})
}

func sorted(in []string) []string {
	out := append([]string(nil), in...)
	for i := range out {
		for j := i + 1; j < len(out); j++ {
			if out[j] < out[i] {
				out[i], out[j] = out[j], out[i]
			}
		}
	}
	return out
}
