// tests/caos-session-list: a WORKER test of std/caos-session-list.
//
// Three sessions under an id new to this execution are listed newest first, and
// `filter` and `limit` narrow the list. The server's refs are shared between
// runs (tests/README.md), so every listing is filtered to that id, and the refs
// are deleted once the listings are read.
package main

import (
	"bytes"
	"crypto/rand"
	"crypto/sha1"
	"fmt"
	"io"
	"net/http"
	"os"
	"slices"
	"strings"
	"time"

	"caos/w"
)

const zeros = "0000000000000000000000000000000000000000"

func arg(name string) string { return strings.TrimSpace(w.Read("/cas/args/" + name)) }

// A session this test makes: its id, its title and its tip's committer time.
type session struct {
	id, title string
	when      int
	tip       string
}

// sessions mints the three tips. It is deterministic in id, so a later stage
// gets the same hashes again rather than carrying them. In id order the times
// are neither rising nor falling, so only sorting by time gives b, a, c.
func sessions(id string) []session {
	all := []session{
		{id: id + "-a", title: "first " + id, when: 1700000200},
		{id: id + "-b", title: "second " + id, when: 1700000300},
		{id: id + "-c", title: "NEEDLE " + id, when: 1700000100},
	}
	for i := range all {
		s := &all[i]
		dir := fmt.Sprintf("/tmp/s%d", i)
		w.Must(os.MkdirAll(dir+"/.caos", 0o755))
		w.Must(os.WriteFile(dir+"/.caos/title", []byte(s.title+"\n"), 0o644))
		w.Put(dir, fmt.Sprintf("/cas/tree%d", i))
		commit := fmt.Sprintf("tree %s\nauthor dev <dev@caos> %d +0000\ncommitter dev <dev@caos> %d +0000\n\nmessage\n",
			w.Hash(fmt.Sprintf("/cas/tree%d", i)), s.when, s.when)
		file := fmt.Sprintf("/tmp/commit%d", i)
		w.Must(os.WriteFile(file, []byte(commit), 0o644))
		s.tip = w.Caos("put-commit", file, fmt.Sprintf("/cas/commit%d", i))
	}
	return all
}

// setRef moves the session's head ref from old to new over git-receive-pack,
// sending no objects: `caos put-commit` already put them on the server
// (tests/actor-ref).
func setRef(s session, old, new string) {
	url := strings.TrimRight(os.Getenv("CAOS_SERVER_URL"), "/")
	w.True(url != "", "this test needs CAOS_SERVER_URL from the runner")
	ref := fmt.Sprintf("refs/caos/v4/sessions/%x/head", s.id)
	command := fmt.Sprintf("%s %s %s\x00 report-status delete-refs\n", old, new, ref)
	var body bytes.Buffer
	fmt.Fprintf(&body, "%04x%s0000", len(command)+4, command)
	if new != zeros { // a delete sends no pack
		header := []byte("PACK\x00\x00\x00\x02\x00\x00\x00\x00")
		sum := sha1.Sum(header)
		body.Write(append(header, sum[:]...))
	}
	resp := w.Check(http.Post(url+"/git-receive-pack", "application/x-git-receive-pack-request", &body))
	defer resp.Body.Close()
	text := string(w.Check(io.ReadAll(resp.Body)))
	w.True(resp.StatusCode == 200 && strings.Contains(text, "ok "+ref),
		"setting %s was not accepted: %s: %q", ref, resp.Status, text)
}

// stage is this test curried for stage s.
func stage(s, id string) string {
	return w.Caos("curry", "--base:@=/cas/args/base", "--stage="+s, "--run-id="+id,
		"--test-salt:@=/cas/args/test-salt", "--list:@=/cas/args/list")
}

// launch makes the sessions and maps over the listings to check.
func launch() {
	nonce := make([]byte, 8)
	_, err := rand.Read(nonce)
	w.Must(err)
	id := fmt.Sprintf("list-test-%x", nonce)
	for _, s := range sessions(id) {
		setRef(s, zeros, s.tip)
	}
	w.Must(os.MkdirAll("/tmp/requests", 0o755))
	for name, args := range map[string][]string{
		"all":   {"--filter=" + id},
		"limit": {"--filter=" + id, "--limit=2"},
		"id":    {"--filter=" + id + "-a"},
		"title": {"--filter=needle " + id},
	} {
		request := w.Caos(append([]string{"prepare-request", "--base:hash=" + w.Hash("/cas/args/list")}, args...)...)
		w.Must(os.WriteFile("/tmp/requests/"+name, []byte(request), 0o644))
	}
	w.Put("/tmp/requests", "/cas/requests")
	w.Caos("map-then", "/cas/requests", "--map:hash="+stage("run", id), "--then:hash="+stage("check", id))
}

// listed checks that a listing holds exactly the sessions want, in that order,
// each with its tip and title, and says each phrase.
func listed(name, out string, want []session, phrases ...string) {
	var got, expect []string
	for _, line := range strings.Split(out, "\n") {
		// A session's line: time, id, tip, title. Only those start with a whole
		// timestamp; the header starts with a count, which can be any number.
		fields := strings.Fields(line)
		if len(fields) <= 2 {
			continue
		}
		if _, err := time.Parse("2006-01-02T15:04:05Z", fields[0]); err == nil {
			got = append(got, fields[1])
		}
	}
	for _, s := range want {
		expect = append(expect, s.id)
		line := fmt.Sprintf("  %s  %s  %q", s.id, s.tip, s.title)
		w.True(strings.Contains(out, line), "%s: no line with %q:\n%s", name, line, out)
	}
	w.True(slices.Equal(got, expect), "%s: listed %v, want %v:\n%s", name, got, expect, out)
	for _, p := range phrases {
		w.True(strings.Contains(out, p), "%s: does not say %q:\n%s", name, p, out)
	}
	fmt.Fprintf(os.Stderr, "  ok: %s\n", name)
}

func check() {
	s := sessions(arg("run-id"))
	a, b, c := s[0], s[1], s[2]
	w.Get("/cas/args/children")
	out := map[string]string{}
	for _, name := range []string{"all", "limit", "id", "title"} {
		out[name] = w.Read("/cas/args/children/" + name)
	}
	// Before the claims, so that a failed one leaves no refs behind.
	for _, one := range s {
		setRef(one, one.tip, zeros)
	}
	listed("all", out["all"], []session{b, a, c}, "3 match ")
	listed("limit", out["limit"], []session{b, a}, "3 match ", "1 older")
	listed("id", out["id"], []session{a}, "1 match ")
	// The filter is lower case and the title is not.
	listed("title", out["title"], []session{c}, "1 match ")
}

func main() {
	w.Main(func() {
		st := ""
		if w.Exists("/cas/args/stage") {
			st = arg("stage")
		}
		switch st {
		case "":
			launch()
		case "run": // one map child: run its request, forward the result
			w.Caos("run-request-then", arg("in"), "--then:hash="+stage("forward", arg("run-id")))
		case "forward":
			w.Caos("forward", "/cas/args/result", "/cas/out")
		case "check":
			check()
			w.Report("caos-session-list: ALL PASS\n")
		default:
			w.True(false, "unknown stage %q", st)
		}
	})
}
