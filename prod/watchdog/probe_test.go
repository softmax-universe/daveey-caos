package main

import (
	"net"
	"os"
	"regexp"
	"strings"
	"testing"
	"time"
)

// A probe that systemd kills sends nothing for the checks it had not reached,
// so its own deadlines must all expire first.
func TestProbeDeadlinesFitTheUnit(t *testing.T) {
	nix, err := os.ReadFile("configuration.nix")
	if err != nil {
		t.Fatal(err)
	}
	_, unit, found := strings.Cut(string(nix), "systemd.services.caos-watchdog-probe = {")
	m := regexp.MustCompile(`TimeoutStartSec = "(\d+)min";`).FindStringSubmatch(unit)
	if !found || m == nil {
		t.Fatal(`no TimeoutStartSec = "<n>min" for caos-watchdog-probe in configuration.nix`)
	}
	limit, err := time.ParseDuration(m[1] + "m")
	if err != nil {
		t.Fatal(err)
	}
	// For what has no deadline of its own: starting up and the local git calls.
	const slack = 15 * time.Second
	if probeWorstCase+slack > limit {
		t.Errorf("the probe can take %s (plus %s slack), but systemd kills it after %s", probeWorstCase, slack, limit)
	}
}

// fakeCommand puts a shell script called name first on PATH.
func fakeCommand(t *testing.T, name, script string) {
	dir := t.TempDir()
	if err := os.WriteFile(dir+"/"+name, []byte("#!/bin/sh\n"+script+"\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+":"+os.Getenv("PATH"))
}

func TestProbeSendsAllChecksWhenSSMFails(t *testing.T) {
	for _, c := range []struct{ name, cachedTicket string }{
		{"no cached ticket", ""},
		{"ticket refresh fails", "caos://stale"},
	} {
		t.Run(c.name, func(t *testing.T) {
			fakeCommand(t, "aws", "echo broken >&2; exit 1")
			fakeCommand(t, "git", "exit 1")
			// probe sets these; put them back afterwards.
			for _, name := range []string{"CAOS_PROBE", "GIT_CONFIG_COUNT", "GIT_CONFIG_KEY_0", "GIT_CONFIG_VALUE_0"} {
				t.Setenv(name, "")
			}
			agent, err := net.ListenPacket("udp", "127.0.0.1:0")
			if err != nil {
				t.Fatal(err)
			}
			defer agent.Close()
			state := t.TempDir()
			if c.cachedTicket != "" {
				if err := os.WriteFile(state+"/ticket", []byte(c.cachedTicket), 0o600); err != nil {
					t.Fatal(err)
				}
			}

			probe(conf{stateDir: state, dogstatsd: agent.LocalAddr().String()})

			if err := agent.SetReadDeadline(time.Now().Add(5 * time.Second)); err != nil {
				t.Fatal(err)
			}
			buf := make([]byte, 2048)
			for _, check := range []string{"caos.probe.iroh", "caos.probe.run", "caos.probe.ssm"} {
				n, _, err := agent.ReadFrom(buf)
				if err != nil {
					t.Fatalf("waiting for %s: %v", check, err)
				}
				if got, want := string(buf[:n]), "_sc|"+check+"|2|"; !strings.HasPrefix(got, want) {
					t.Errorf("got %q, want prefix %q", got, want)
				}
			}
		})
	}
}

// A command SSM never finishes, or an aws CLI that never returns, is an outcome
// within the wait.
func TestRunIsBoundedByWait(t *testing.T) {
	for _, c := range []struct{ name, script, status string }{
		{"send hangs", "exec sleep 60", statusSendFailed},
		{"never finishes", `case "$*" in
*send-command*) echo '{"Command":{"CommandId":"x"}}' ;;
*) echo '{"Status":"InProgress"}' ;;
esac`, statusNoAnswer},
	} {
		t.Run(c.name, func(t *testing.T) {
			fakeCommand(t, "aws", c.script)
			started := time.Now()
			inv := conf{}.run("true", time.Second, 3*time.Second)
			if inv.Status != c.status {
				t.Errorf("status %q, want %q (%s)", inv.Status, c.status, inv.StandardErrorContent)
			}
			if took := time.Since(started); took > 3*time.Second+2*pipeWait {
				t.Errorf("took %s", took)
			}
		})
	}
}
