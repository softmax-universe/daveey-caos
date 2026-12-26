// tests/caosd-fork-store runs prod/caosd-fork's pack-test.sh and
// offsite-test.sh. Each makes its own git stores in a temporary directory and
// writes its copies to a directory in place of S3.
package main

import (
	"os"
	"os/exec"

	"caos/w"
)

func run(name string, args ...string) (string, error) {
	// A file and not a pipe: a job that a script leaves behind would hold a
	// pipe open, and the wait for it would not end.
	log := w.Check(os.CreateTemp("", "log"))
	defer log.Close()
	cmd := exec.Command(name, args...)
	cmd.Env = append(os.Environ(), "HOME=/tmp")
	cmd.Stdout, cmd.Stderr = log, log
	err := cmd.Run()
	return string(w.Check(os.ReadFile(log.Name()))), err
}

func must(name string, args ...string) {
	out, err := run(name, args...)
	w.True(err == nil, "%s %v: %v\n%s", name, args, err, out)
}

func main() {
	w.Main(func() {
		// The scripts find each other, and stack/explode-packs, as they lie in
		// the repository.
		w.GetAll("/cas/args/caosd-fork")
		w.Get("/cas/args/explode-packs")
		must("mkdir", "-p", "/tmp/tree/prod", "/tmp/tree/stack")
		must("cp", "-RL", "/cas/args/caosd-fork", "/tmp/tree/prod/caosd-fork")
		must("cp", "-L", "/cas/args/explode-packs", "/tmp/tree/stack/explode-packs")

		report := ""
		for _, test := range []string{"pack-test.sh", "offsite-test.sh"} {
			w.Step(test)
			out, err := run("/tmp/tree/prod/caosd-fork/" + test)
			w.True(err == nil, "%s: %v\n%s", test, err, out)
			report += test + ":\n" + out
		}
		w.Report(report + "caosd-fork-store: ALL PASS\n")
	})
}
