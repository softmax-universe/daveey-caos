package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"strings"

	"caos/w"
)

// delivery is how a post to Slack ended: posted or postFailed.
type delivery interface{ delivery() }

type posted struct{}

// postFailed says why nothing is known to have arrived. The reason is safe to
// log: it never holds the webhook URL, which is a secret.
type postFailed struct{ reason string }

func (posted) delivery()     {}
func (postFailed) delivery() {}

// post sends one message to #alerts-caos through the incoming webhook. Every
// human-facing word this program or its Claude session emits goes through
// here: the poller's "something is alerting", the session's report, and its
// requests for a human to do what it may not. A failure is returned, not
// fatal: notify and tell decide what it means.
func post(c conf, text string) delivery {
	// Not c.secret, which dies: a webhook that cannot be read is a failed post.
	file, err := os.ReadFile(c.secretsDir + "/slack-webhook")
	if err != nil {
		return postFailed{err.Error()}
	}
	webhook := strings.TrimSpace(string(file))
	if webhook == "" {
		return postFailed{"secret slack-webhook is empty"}
	}
	body := w.Check(json.Marshal(map[string]string{"text": text}))
	req, err := http.NewRequest(http.MethodPost, webhook, bytes.NewReader(body))
	if err != nil {
		return postFailed{"the slack-webhook secret is not a URL"} // err quotes it
	}
	req.Header.Set("Content-Type", "application/json")
	resp, err := (&http.Client{Timeout: c.notifyLimit}).Do(req)
	if err != nil {
		// A *url.Error quotes the URL; what it wraps does not.
		var quoting *url.Error
		if errors.As(err, &quoting) {
			err = quoting.Err
		}
		return postFailed{"slack webhook: " + err.Error()}
	}
	defer resp.Body.Close()
	reply, err := io.ReadAll(resp.Body)
	if err != nil {
		return postFailed{fmt.Sprintf("slack webhook: %s: reading the reply: %s", resp.Status, err)}
	}
	if resp.StatusCode != http.StatusOK {
		// An error page can echo the path it was asked for.
		said := strings.TrimSpace(string(reply))
		if path := req.URL.RequestURI(); len(path) > 1 {
			said = strings.ReplaceAll(said, path, "<webhook>")
		}
		return postFailed{fmt.Sprintf("slack webhook: %s: %s", resp.Status, said)}
	}
	return posted{}
}

// notify is post for a caller that needs the message to arrive, such as a
// session asking a human: it dies if it did not.
func notify(c conf, text string) {
	switch d := post(c, text).(type) {
	case posted:
	case postFailed:
		w.True(false, "%s", d.reason)
	default:
		w.True(false, "unknown delivery %T", d)
	}
}

// tell is post for the respond loop, where Slack is optional work: a failure
// is logged and the incident goes on. Nothing is queued or sent again.
func tell(c conf, text string) {
	switch d := post(c, text).(type) {
	case posted:
	case postFailed:
		heading, _, _ := strings.Cut(text, "\n")
		fmt.Fprintf(os.Stderr, "not posted to slack: %q: %s\n", heading, d.reason)
	default:
		w.True(false, "unknown delivery %T", d)
	}
}
