// tests/go-vet — a WORKER test: no client, no repo, no sub-runs.
//
// Runs `go vet` over std/go/prelude and every Go file under std/, offline, with
// std/go's toolchain and vendored dependencies.
//
// The files are found by walking the tree, so a new worker is vetted without
// being listed here. They are vetted inside a copy of the prelude module, as
// they are built (std/go's /worker, std/go-build): each directory of std/ that
// holds Go becomes one package of that module, and the prelude's own sources
// replace the image's copy of them.
package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"

	"caos/w"
)

const (
	std     = "/cas/args/in/DEEP-DEPS/std"
	module  = "/tmp/go-vet/module"
	prelude = "go/prelude/"
)

// copied lists the Go files put into the module, relative to std/.
var copied []string

// collect copies the Go files under std/<dir> into the module. It fetches one
// level at a time and never enters DEEP-DEPS: those mounts hold whole images,
// and whatever Go is in them is vetted where it lives.
func collect(dir string) {
	path := filepath.Join(std, dir)
	w.Get(path)
	for _, entry := range w.Check(os.ReadDir(path)) {
		name := filepath.Join(dir, entry.Name())
		switch {
		case entry.IsDir():
			if entry.Name() != "DEEP-DEPS" {
				collect(name)
			}
		case entry.Type().IsRegular() && strings.HasSuffix(name, ".go"):
			dst := filepath.Join(module, "std", name)
			if rest, ok := strings.CutPrefix(name, prelude); ok {
				dst = filepath.Join(module, rest)
			}
			w.Must(os.MkdirAll(filepath.Dir(dst), 0o755))
			source := w.Read(filepath.Join(std, name))
			// The image's copy of a prelude file is read-only.
			w.Must(os.RemoveAll(dst))
			w.Must(os.WriteFile(dst, []byte(source), 0o644))
			copied = append(copied, name)
		}
	}
}

// run runs a command in dir, failing with everything it printed.
func run(dir, name string, args ...string) {
	cmd := exec.Command(name, args...)
	cmd.Dir = dir
	out, err := cmd.CombinedOutput()
	w.True(err == nil, "%s %s: %v\n%s", name, strings.Join(args, " "), err, strings.TrimSpace(string(out)))
}

func main() {
	w.Main(func() {
		// `cp -RL`: an image's contents are symlinks into /nix/store.
		w.Must(os.MkdirAll(module, 0o755))
		run("/", "cp", "-RL", "/gomod/.", module)
		run("/", "chmod", "-R", "u+w", module)

		w.Get("/cas/args/in")
		w.Get("/cas/args/in/DEEP-DEPS")
		collect("")

		// A walk that found nothing would vet the image's prelude alone and
		// pass.
		var inPrelude, workers int
		for _, name := range copied {
			if strings.HasPrefix(name, prelude) {
				inPrelude++
			} else {
				workers++
			}
		}
		w.True(inPrelude > 0 && workers > 0, "found %d prelude and %d other Go files under std/", inPrelude, workers)

		w.Step("go vet: " + strings.Join(copied, " "))
		run(module, "go", "vet", "./...")
		w.Report("go-vet: ALL PASS\n")
	})
}
