# runner-fork: a container runner for the fork's own server, in an auto-scaling group.
#
# It is runner-prod with the fork server's tickets and without Datadog. What
# is added is that the group follows the work, where production's has a fixed size:
#
#  - More: the server reports how many container jobs wait (queue-metric.nix), and an
#    alarm on that number adds machines (tofu/main.tf).
#  - Fewer: jobs are spread over all machines, so none is ever idle for long. Instead
#    each one asks the server whether the others could do all the work with room to
#    spare. If so for `spareMinutes`, one of them leaves, the least busy first. AWS
#    cannot choose, because a claimed job has no deadline: remove a machine that holds
#    one and the server waits for it forever, and so does every caller. So the group
#    protects its machines, and one that leaves first takes no more jobs and finishes
#    those it has. If jobs wait before that is done, it stays.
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

  options.caos.runnerFork = {
    spareMinutes = lib.mkOption {
      type = lib.types.ints.positive;
      default = 15;
      description = "Minutes that the other machines must have had room for all the work before one leaves.";
    };
    fullPercent = lib.mkOption {
      type = lib.types.ints.between 1 100;
      default = 75;
      description = "How much of the slots of the others the work may take for them to have room.";
    };
  };

  config = {
    caos.datadog.enable = false;
    caos.runner.ticketPrefix = "daveey-caos/runner-ticket";
    caos.runner.token = true;

    systemd.timers.caos-shrink = {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnActiveSec = "5min";
        OnUnitActiveSec = "1min";
        AccuracySec = "5s";
      };
    };
    # Once it has finished its jobs, runnerd ends. Without this its unit would start it again.
    systemd.services.caos-runner.unitConfig.ConditionPathExists = "!/run/caos-shrink/leaving";
    systemd.services.caos-shrink = {
      description = "Leave the auto-scaling group when the other machines can do the work";
      path = [
        config.virtualisation.docker.package
        config.systemd.package
        pkgs.awscli2
        pkgs.coreutils
        pkgs.curl
        pkgs.jq
      ];
      serviceConfig = {
        Type = "oneshot";
        RuntimeDirectory = "caos-shrink";
        RuntimeDirectoryPreserve = true;
      };
      script = ''
        set -euo pipefail
        export AWS_DEFAULT_REGION=${config.caos.secretsRegion}
        # When the others last had no room, and the mark of a machine that leaves.
        needed=/run/caos-shrink/needed
        leaving=/run/caos-shrink/leaving
        if [ ! -e "$needed" ]; then touch "$needed"; fi

        metadata() {
          local token
          token=$(curl -sf -X PUT http://169.254.169.254/latest/api/token \
            -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')
          curl -sf -H "X-aws-ec2-metadata-token: $token" "http://169.254.169.254/latest/meta-data/$1"
        }
        runs() { systemctl is-active --quiet caos-runner; }
        drain() { docker kill --signal USR1 caos-runner >/dev/null; }
        stay() {
          aws ec2 delete-tags --resources "$1" --tags Key=caos-leaving
          touch "$needed"
          rm -f "$leaving"
          if runs; then
            docker kill --signal USR2 caos-runner >/dev/null
          else
            systemctl start --no-block caos-runner
          fi
        }

        # The container slots of the whole server, "<free> <busy> <jobs that wait>".
        # Nothing if the server cannot be asked, or this machine's runner does not run.
        slots=
        if runs; then
          gateway=$(docker inspect --format '{{(index .NetworkSettings.Networks "caos-net").IPAddress}}' caos-runner)
          if pools=$(curl -sf --max-time 20 -H @- "http://$gateway/runner/pools" -H 'Host: caos-server' \
            <<<"Authorization: Bearer $(cat /run/caos-runner-token)"); then
            slots=$(jq -r '[.pools[] | select(.pool == "linux")]
              | "\(map(.idle_slots) | add // 0) \(map(.busy_slots) | add // 0) \(map(.queued_jobs) | add // 0)"' <<<"$pools")
          fi
        fi
        read -r free busy waiting <<<"''${slots:-0 0 0}"

        if [ -e "$leaving" ]; then
          me=$(metadata instance-id)
          if runs; then
            if [ "$waiting" -gt 0 ] && [ "$free" -eq 0 ]; then
              echo "$waiting job(s) wait: staying"
              stay "$me"
            else
              drain
            fi
            exit 0
          fi
          echo "all jobs done: leaving"
          if ! aws autoscaling terminate-instance-in-auto-scaling-group \
            --instance-id "$me" --should-decrement-desired-capacity >/dev/null; then
            stay "$me"
            exit 1
          fi
          exit 0
        fi

        workers=$(docker ps -q --filter label=caos.runnerd.owner | wc -l)
        if [ -n "$slots" ]; then
          others=$((free + busy - ${toString config.caos.runner.slots}))
          if [ $(((busy + waiting) * 100)) -gt $((others * ${toString cfg.fullPercent})) ]; then
            touch "$needed"
          fi
        elif [ "$workers" -gt 0 ]; then
          touch "$needed"
        fi
        # A minute more for each job here, so that the least busy machine is first.
        spare=$((($(date +%s) - $(stat -c %Y "$needed")) / 60))
        if [ "$spare" -lt $((${toString cfg.spareMinutes} + workers)) ]; then exit 0; fi

        me=$(metadata instance-id)
        group=$(aws autoscaling describe-auto-scaling-instances --instance-ids "$me" \
          --query 'AutoScalingInstances[0].AutoScalingGroupName' --output text)
        read -r least wanted < <(aws autoscaling describe-auto-scaling-groups \
          --auto-scaling-group-names "$group" \
          --query 'AutoScalingGroups[0].[MinSize,DesiredCapacity]' --output text)
        if [ "$wanted" -le "$least" ]; then exit 0; fi

        # One at a time: what the others can take was counted with all of them. Of two
        # that say so at once, the first by name goes.
        first_leaving() {
          aws ec2 describe-instances --filters "Name=tag:aws:autoscaling:groupName,Values=$group" \
            Name=tag-key,Values=caos-leaving Name=instance-state-name,Values=pending,running,stopping,shutting-down \
            --query 'Reservations[].Instances[].[InstanceId]' --output text | sort | head -n 1
        }
        other=$(first_leaving)
        if [ -n "$other" ] && [ "$other" != "$me" ]; then
          touch "$needed"
          exit 0
        fi
        aws ec2 create-tags --resources "$me" --tags "Key=caos-leaving,Value=$(date -u +%FT%TZ)"
        sleep 10
        if [ "$(first_leaving)" != "$me" ]; then
          touch "$needed"
          aws ec2 delete-tags --resources "$me" --tags Key=caos-leaving
          exit 0
        fi
        echo "the others have had room for $spare minutes: taking no more jobs, $workers still run"
        touch "$leaving"
        if runs; then drain; fi
      '';
    };
  };
}
