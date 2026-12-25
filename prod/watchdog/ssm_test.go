package main

import "testing"

func TestReserved(t *testing.T) {
	for _, c := range []struct {
		command string
		refused bool
	}{
		{"rm -rf /data/caos/stack", true},
		{"rm -rf -- /data/caos/stack", true},
		{"rm --recursive --force /data/caos/stack", true},
		{`rm -rf "/data/caos/stack"`, true},
		{"rm -rf '/data/caos/stack/git'", true},
		{"rm -rf /tmp/x /data/caos/stack", true},
		{"rm -rf /data/caos", true},
		{"rm -rf /data/caos/", true},
		{"rm -rf /data/*", true},
		{`bash -c "rm -rf /data"`, true},
		{"cd /tmp\nrm -rf -- /data/caos/stack", true},
		{"docker rm x", true},
		{"docker container rm -f x", true},
		{"docker image rm x", true},
		{"docker volume rm x", true},
		{"docker volume remove x", true},
		{"docker image prune -a", true},
		{"docker image prune -f --all", true},
		{"docker image prune -af", true},
		{"docker system prune -f -a", true},
		{"docker compose down -v", true},
		{"docker compose -f x.yml down --volumes", true},
		{"docker-compose down -v", true},

		{"docker image prune -f", false},
		{"docker builder prune -f", false},
		{"docker stop worker-1", false},
		{"docker compose down", false},
		{"docker run --rm -v /data/caos/stack:/s:ro alpine ls /s", false},
		{"systemctl restart caosd", false},
		{"journalctl --vacuum-size=2G", false},
		{"nix-collect-garbage -d", false},
		{"cat /data/caos/stack/iroh/ticket", false},
		{"ls -lt /data/caos/stack/git/objects/pack | head", false},
		{"du -sh /data/caos/stack/*", false},
		{"rm -f /tmp/x; cat /data/caos/stack/iroh/ticket", false},
		{"rm -f /tmp/x && ls /data", false},
		{"rm -rf /data/tmp", false},
	} {
		if m := reserved.FindString(c.command); (m != "") != c.refused {
			t.Errorf("%q: refused = %v (matched %q), want %v", c.command, m != "", m, c.refused)
		}
	}
}
