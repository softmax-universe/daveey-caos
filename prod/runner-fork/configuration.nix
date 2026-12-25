# runner-fork: a container runner for the fork's own server, in an auto-scaling group.
#
# It is runner-prod with the fork server's tickets and without Datadog. What
# is added is that the group follows the work, where production's has a fixed size:
#
#  - More: the server reports how many container jobs wait (queue-metric.nix), and an
#    alarm on that number adds machines (tofu/main.tf).
#  - Fewer: a machine that had no job for `idleMinutes` removes itself. AWS cannot
#    choose, because a claimed job has no deadline: remove a machine that holds one
#    and the server waits for it forever, and so does every caller. So the group
#    protects its machines, and each one first stops taking jobs, then leaves.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.caos.runnerFork;
in
{
  imports = [
    ../runner/configuration.nix
    ./cache.nix
  ];

  options.caos.runnerFork.idleMinutes = lib.mkOption {
    type = lib.types.ints.positive;
    default = 30;
    description = "Minutes without a job after which the machine leaves its group.";
  };

  config = {
    caos.datadog.enable = false;
    caos.runner.ticketPrefix = "daveey-caos/runner-ticket";
    caos.runner.token = true;

    systemd.timers.caos-idle = {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnActiveSec = "5min";
        OnUnitActiveSec = "1min";
        AccuracySec = "5s";
      };
    };
    systemd.services.caos-idle = {
      description = "Leave the auto-scaling group when there has been no job for ${toString cfg.idleMinutes} minutes";
      path = [
        config.virtualisation.docker.package
        config.systemd.package
        pkgs.awscli2
        pkgs.coreutils
        pkgs.curl
      ];
      serviceConfig = {
        Type = "oneshot";
        RuntimeDirectory = "caos-idle";
        RuntimeDirectoryPreserve = true;
      };
      script = ''
        set -euo pipefail
        export AWS_DEFAULT_REGION=${config.caos.secretsRegion}
        busy=/run/caos-idle/busy
        if [ ! -e "$busy" ]; then touch "$busy"; fi

        # A runner that does not run counts as idle: the machine is no use.
        if systemctl is-active --quiet caos-runner; then
          workers=$(docker ps -q --filter label=caos.runnerd.owner)
          if [ -n "$workers" ]; then
            touch "$busy"
            exit 0
          fi
        fi
        idle=$(( ($(date +%s) - $(stat -c %Y "$busy")) / 60 ))
        if [ "$idle" -lt ${toString cfg.idleMinutes} ]; then exit 0; fi

        token=$(curl -sf -X PUT http://169.254.169.254/latest/api/token \
          -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')
        me=$(curl -sf -H "X-aws-ec2-metadata-token: $token" \
          http://169.254.169.254/latest/meta-data/instance-id)
        group=$(aws autoscaling describe-auto-scaling-instances --instance-ids "$me" \
          --query 'AutoScalingInstances[0].AutoScalingGroupName' --output text)
        read -r least wanted < <(aws autoscaling describe-auto-scaling-groups \
          --auto-scaling-group-names "$group" \
          --query 'AutoScalingGroups[0].[MinSize,DesiredCapacity]' --output text)
        if [ "$wanted" -le "$least" ]; then exit 0; fi

        if systemctl is-active --quiet caos-runner; then
          docker kill --signal USR1 caos-runner >/dev/null
          # A poll that was already waiting ends within a minute. If it brought a job,
          # the runner finishes that, and its unit starts it again: stay.
          if ! timeout 90 docker wait caos-runner >/dev/null; then
            touch "$busy"
            exit 0
          fi
        fi
        systemctl stop caos-runner
        echo "no job for $idle minutes: leaving $group"
        if ! aws autoscaling terminate-instance-in-auto-scaling-group \
          --instance-id "$me" --should-decrement-desired-capacity >/dev/null; then
          touch "$busy"
          systemctl start --no-block caos-runner
          exit 1
        fi
      '';
    };
  };
}
