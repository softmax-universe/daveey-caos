# For the fork's own server: how many container jobs wait for a runner, once a
# minute, as CloudWatch metric `daveey-caos WaitingJobs`. The runner group grows by it.
#
# Only the pool `linux`: a job that needs a Mac or the nix store cannot run on the
# machines of that group, however many there are. A job that waits while a slot is
# free waits for one busy worker, which another machine would not help either.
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
    path = [
      pkgs.awscli2
      pkgs.curl
      pkgs.jq
    ];
    serviceConfig = {
      Type = "oneshot";
      DynamicUser = true;
      TimeoutStartSec = 50;
    };
    script = ''
      set -euo pipefail
      # A server that is still starting is no error: a unit that fails while the host
      # switches fails the whole deploy. Refused, timed out, empty answer, reset.
      pools=$(curl -sf --max-time 10 http://127.0.0.1:9090/runner/pools) || {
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
      waiting=$(jq '[.pools[] | select(.pool == "linux" and .idle_slots == 0) | .queued_jobs] | add // 0' <<<"$pools")
      aws cloudwatch put-metric-data --region us-west-2 --namespace daveey-caos \
        --metric-name WaitingJobs --unit Count --value "$waiting"
    '';
  };
}
