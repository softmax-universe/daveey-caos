// tests/read-trace: a WORKER test of std/read-trace.
//
// A malformed hash, a hash with nothing recorded and a real run's trace each
// come back as text. A job error in any of them fails that sub-run, and with it
// this test.
//
// The real run is the malformed-hash request itself: it has run by the time its
// trace is asked for. Every request carries an id new to this execution, so
// none is answered from the cache, which would leave no record of its own.
package main

import (
	"crypto/rand"
	"crypto/sha1"
	"fmt"
	"os"
	"strings"

	"caos/w"
)

func arg(name string) string { return strings.TrimSpace(w.Read("/cas/args/" + name)) }

func request(hash string) string {
	return w.Caos("prepare-request", "--base:hash="+w.Hash("/cas/args/read-trace"), "--hash="+hash)
}

// stage is this test curried for stage s.
func stage(s, id string) string {
	return w.Caos("curry", "--base:@=/cas/args/base", "--stage="+s, "--run-id="+id,
		"--test-salt:@=/cas/args/test-salt", "--read-trace:@=/cas/args/read-trace")
}

// The two values that are no run's ArgTree, both new with each id.
func malformed(id string) string  { return "not-a-hash-" + id }
func unrecorded(id string) string { return fmt.Sprintf("%x", sha1.Sum([]byte("unrecorded "+id))) }

func says(what, path string, phrases ...string) {
	out := w.Read(path)
	for _, p := range phrases {
		w.True(strings.Contains(out, p), "%s: does not say %q:\n%s", what, p, out)
	}
	fmt.Fprintf(os.Stderr, "  ok: %s\n", what)
}

func main() {
	w.Main(func() {
		st := ""
		if w.Exists("/cas/args/stage") {
			st = arg("stage")
		}
		switch st {
		case "":
			nonce := make([]byte, 8)
			_, err := rand.Read(nonce)
			w.Must(err)
			id := fmt.Sprintf("%x", nonce)
			w.Must(os.MkdirAll("/tmp/requests", 0o755))
			w.Must(os.WriteFile("/tmp/requests/malformed", []byte(request(malformed(id))), 0o644))
			w.Must(os.WriteFile("/tmp/requests/unrecorded", []byte(request(unrecorded(id))), 0o644))
			w.Put("/tmp/requests", "/cas/requests")
			w.Caos("map-then", "/cas/requests", "--map:hash="+stage("run", id), "--then:hash="+stage("real", id))
		case "run": // one map child: run its request, forward the result
			w.Caos("run-request-then", arg("in"), "--then:hash="+stage("forward", arg("run-id")))
		case "forward":
			w.Caos("forward", "/cas/args/result", "/cas/out")
		case "real":
			id := arg("run-id")
			w.Get("/cas/args/children")
			says("a malformed hash", "/cas/args/children/malformed", "not a hash: "+malformed(id))
			says("a hash with nothing recorded", "/cas/args/children/unrecorded",
				"nothing recorded under "+unrecorded(id))
			// The request that ran as the first child: the same args, so the
			// same hash.
			ran := request(malformed(id))
			w.Caos("run-request-then", request(ran), "--then:hash="+stage("check", id))
		case "check":
			ran := request(malformed(arg("run-id")))
			says("a real run's trace", "/cas/args/result",
				"trace of "+ran+"\nnodes: ", "---- tree to depth 3")
			w.Report("read-trace: ALL PASS\n")
		default:
			w.True(false, "unknown stage %q", st)
		}
	})
}
