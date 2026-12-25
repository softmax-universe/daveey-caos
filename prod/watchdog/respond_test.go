package main

import (
	"os"
	"strings"
	"testing"
	"time"
)

// A process claude leaves behind holds its output open. The session is over
// all the same: the loop that runs it also polls Datadog and posts to Slack.
func TestSessionIsBoundedWhenAChildHoldsItsOutput(t *testing.T) {
	for _, c := range []struct {
		name, script string
		limit        time.Duration
		exitCode     int
		report       []string
	}{
		{"killed at the limit", "echo partial; echo trouble >&2; sleep 60 & sleep 60",
			time.Second, -1, []string{"session killed after 1s", "partial", "trouble"}},
		{"exits with a result", `sleep 60 & echo '{"result":"all fixed"}'`,
			time.Minute, 0, []string{"all fixed"}},
		{"exits with a failure", "echo trouble >&2; sleep 60 & exit 7",
			time.Minute, 7, []string{"claude exited 7", "trouble"}},
	} {
		t.Run(c.name, func(t *testing.T) {
			fakeCommand(t, "claude", c.script)
			dir := t.TempDir()
			for _, name := range []string{"CLAUDE.md", "settings.json", "anthropic-api-key"} {
				if err := os.WriteFile(dir+"/"+name, []byte("x"), 0o600); err != nil {
					t.Fatal(err)
				}
			}
			config := conf{stateDir: t.TempDir(), secretsDir: dir, runbookDir: dir, sessionLimit: c.limit}

			started := time.Now()
			r := session(config, &incident{ID: "test"}, nil)
			// The slack is for a loaded machine; unbounded, this takes 60s.
			if took, most := time.Since(started), min(c.limit, time.Second)+pipeWait+10*time.Second; took > most {
				t.Errorf("took %s, want at most %s", took, most)
			}
			if r.ExitCode != c.exitCode {
				t.Errorf("exit code %d, want %d", r.ExitCode, c.exitCode)
			}
			for _, want := range c.report {
				if !strings.Contains(r.Report, want) {
					t.Errorf("report %q does not contain %q", r.Report, want)
				}
			}
		})
	}
}
