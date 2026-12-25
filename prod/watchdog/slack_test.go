package main

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"runtime"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

// Slack is optional work on the loop that runs the responder: whether the
// webhook fails or never answers, the incident is saved, sessions run and the
// incident closes.
func TestRespondCarriesOnWhenSlackFails(t *testing.T) {
	for _, c := range []struct {
		name   string
		limit  time.Duration
		answer func(w http.ResponseWriter, r *http.Request, over <-chan struct{})
	}{
		{"returns 500", 10 * time.Second, func(w http.ResponseWriter, r *http.Request, _ <-chan struct{}) {
			http.Error(w, "no such hook: "+r.URL.Path, http.StatusInternalServerError)
		}},
		{"never answers", 200 * time.Millisecond, func(_ http.ResponseWriter, _ *http.Request, over <-chan struct{}) {
			<-over
		}},
	} {
		t.Run(c.name, func(t *testing.T) {
			var posts atomic.Int32
			over := make(chan struct{})
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				posts.Add(1)
				c.answer(w, r, over)
			}))
			t.Cleanup(func() { close(over); server.Close() })

			secrets := t.TempDir()
			if err := os.WriteFile(secrets+"/slack-webhook", []byte(server.URL+"/services/hush\n"), 0o600); err != nil {
				t.Fatal(err)
			}
			config := conf{stateDir: t.TempDir(), secretsDir: secrets, notifyLimit: c.limit,
				poll: time.Millisecond, settle: time.Millisecond}
			l := ledger{config.stateDir}

			log, err := os.Create(t.TempDir() + "/stderr")
			if err != nil {
				t.Fatal(err)
			}
			stderr := os.Stderr
			os.Stderr = log
			t.Cleanup(func() { os.Stderr = stderr })

			// One alert until its session, then a second until its own, then
			// one more look at both, then neither: every message the loop has
			// short of the caps.
			first, second := alert{MonitorID: 1, Name: "one"}, alert{MonitorID: 2, Name: "two"}
			sessions, after := 0, 0
			query := func(conf) []alert {
				switch sessions {
				case 0:
					return []alert{first}
				case 1:
					return []alert{first, second}
				}
				after++
				switch after {
				case 1:
					return []alert{first, second}
				case 2:
					return nil
				}
				runtime.Goexit() // the only way out of the daemon
				return nil
			}
			investigate := func(conf, *incident, []alert) run {
				if l.load() == nil {
					t.Error("the session started before the incident was saved")
				}
				sessions++
				return run{StartedAt: time.Now(), Alerts: []string{first.key(), second.key()}[:sessions]}
			}

			done := make(chan struct{})
			go func() {
				defer close(done)
				respond(config, query, investigate)
			}()
			select {
			case <-done:
			case <-time.After(30 * time.Second):
				t.Fatal("the loop is stuck")
			}

			if sessions != 2 {
				t.Errorf("%d sessions, want 2", sessions)
			}
			// alerting, report, also alerting, report, unresolved, resolved
			if n := posts.Load(); n != 6 {
				t.Errorf("%d posts, want 6", n)
			}
			var closed incident
			history, err := os.ReadFile(l.historyPath())
			if err != nil {
				t.Fatal(err)
			}
			if err := json.Unmarshal(history, &closed); err != nil || len(closed.Runs) != 2 {
				t.Errorf("history %s (%v), want one incident with 2 runs", history, err)
			}

			// A session asking for a human must hear that it did not arrive.
			failure := func() (failure string) {
				defer func() { failure = fmt.Sprint(recover()) }()
				notify(config, "help")
				return
			}()
			if !strings.Contains(failure, "slack webhook: ") {
				t.Errorf("notify ended with %q, want a failure", failure)
			}

			logged, err := os.ReadFile(log.Name())
			if err != nil {
				t.Fatal(err)
			}
			if n := strings.Count(string(logged), "not posted to slack: "); n != 6 {
				t.Errorf("%d failures logged, want 6:\n%s", n, logged)
			}
			if all := string(logged) + failure; strings.Contains(all, "hush") {
				t.Errorf("the webhook URL leaked:\n%s", all)
			}
		})
	}
}
