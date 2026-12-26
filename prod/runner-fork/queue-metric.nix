# For the fork's own server: how many container jobs wait for a runner, once a
# minute, as CloudWatch metric `daveey-caos WaitingJobs`. The runner group grows by it,
# and sooner by `WaitingWithoutMachine` when it has no machine at all.
#
# Only the pools `linux` and `linux-nix`: a job that needs a Mac cannot run on the
# machines of that group, however many there are. And only jobs that lack a runner
# (`lacking_runner`, design/runner-protocol.md), not those that wait for one busy worker.
# Free slots say nothing: an idle worker of another image is one too.
{ config, pkgs, ... }:
{
  systemd.timers.caos-queue-metric = {
    wantedBy = [ "timers.target" ];
    timerConfig = {
      OnCalendar = "minutely";
      AccuracySec = "1s";
    };
  };
  systemd.services.caos-queue-metric = {
    description = "Report waiting container jobs to CloudWatch";
    requires = [ "caosd-runner-token.service" ];
    after = [ "caosd-runner-token.service" ];
    path = [
      pkgs.awscli2
      pkgs.curl
      pkgs.jq
    ];
    serviceConfig = {
      Type = "oneshot";
      DynamicUser = true;
      # The server tells its queue only to who has the runner token (prod/caosd-fork).
      EnvironmentFile = "/data/caos/runner-token.env";
      TimeoutStartSec = 50;
    };
    script = ''
      set -euo pipefail
      # A server that is still starting is no error: a unit that fails while the host
      # switches fails the whole deploy. Refused, timed out, empty answer, reset.
      pools=$(curl -sf --max-time 10 -H @- http://127.0.0.1:9090/runner/pools \
        <<<"Authorization: Bearer $CAOS_RUNNER_TOKEN") || {
        status=$?
        case "$status" in
          7 | 28 | 52 | 56)
            echo "the server does not answer (curl $status): nothing to report"
            exit 0
            ;;
        esac
        echo "asking for the queue failed (curl $status)" >&2
        exit "$status"
      }
      waiting=$(jq '[.pools[] | select(.pool == "linux" or .pool == "linux-nix") | .lacking_runner] | add // 0' <<<"$pools")
      # The same, but 0 as soon as any machine of the group has slots here: with none,
      # a job waits for a whole machine to start, so the alarm for this one acts sooner.
      alone=$(jq '[.pools[] | select(.pool == "linux" or .pool == "linux-nix")]
        | if (map(.total_slots) | add // 0) == 0 then (map(.queued_jobs) | add // 0) else 0 end' <<<"$pools")
      aws cloudwatch put-metric-data --region us-west-2 --namespace daveey-caos \
        --metric-data "MetricName=WaitingJobs,Unit=Count,Value=$waiting" \
        "MetricName=WaitingWithoutMachine,Unit=Count,Value=$alone"
    '';
  };
}
