package main

import (
	"os"
	"path/filepath"
	"testing"
)

// calls runs recordRevision with an `aws` that only writes down its arguments.
func calls(t *testing.T, param string) string {
	t.Helper()
	dir := t.TempDir()
	log := filepath.Join(dir, "log")
	fake := "#!/bin/sh\necho \"$@\" >> " + log + "\n"
	if err := os.WriteFile(filepath.Join(dir, "aws"), []byte(fake), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
	recordRevision(param, "abc")
	made, err := os.ReadFile(log)
	if err != nil && !os.IsNotExist(err) {
		t.Fatal(err)
	}
	return string(made)
}

func TestRecordRevision(t *testing.T) {
	if made := calls(t, ""); made != "" {
		t.Errorf("a driver with no parameter called aws %s", made)
	}
	want := "ssm put-parameter --region us-east-1 --name /p --value abc --overwrite\n"
	if made := calls(t, "/p"); made != want {
		t.Errorf("called aws %q, want %q", made, want)
	}
}
