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
#
#  - Fresh: a machine whose disk is nearly full leaves the same way, and the group starts
#    another. Unused images are removed before that (image-cleanup.nix), but nothing
#    collects the store of the nix jobs.
#
# Each machine takes nix jobs too, where production has one machine for them with a disk
# that outlives it. Here the store lives as long as the machine, and a new one starts with
# what store-fill.nix puts there. image-fill.nix fetches the large images of the others.
#
# With `caos.cogletRunner.enable` a machine runs coglets too, off by default. It then takes
# no nix jobs: their builds use every core for minutes, and a coglet whose step gets no CPU
# for 2 s is faulted. Coglets go before jobs when both want the CPU. A machine that leaves
# hands its runtimes to the others, or to the next one if it was the last.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.caos.runnerFork;
  # Once it has finished its jobs, runnerd ends. Without this its unit would start it
  # again. Not ConditionPathExists: systemd does not look at that when it restarts a unit.
  staysEnded.serviceConfig.ExecCondition = "${pkgs.coreutils}/bin/test ! -e /run/caos-shrink/leaving";
in
{
  imports = [
    ../coglet-runner/configuration.nix
    ../runner/configuration.nix
    ./cache.nix
    ./image-cleanup.nix
    ./image-fill.nix
    ./server-address.nix
    ./store-fill.nix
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
      description = "How much of the slots, and of the processors, of the others the work may take for them to have room.";
    };
    fullDiskPercent = lib.mkOption {
      type = lib.types.ints.between 61 100;
      default = 85;
      description = "How full the disk may be before another machine takes this one's place.";
    };
  };

  config = {
    caos.datadog.enable = false;
    caos.runner.ticketPrefix = "daveey-caos/runner-ticket";
    caos.runner.token = true;
    caos.runner.nixSlots = lib.mkDefault 3;
    # A container's start unmounts an overlay, and Linux then writes out all data of the
    # disk that is still in memory. By default that may be 20% of it, 12 GB here, and one
    # job that writes a lot kept every start on its machine waiting for minutes. With this
    # they took 6 s, and a large Rust build took as long as before.
    boot.kernel.sysctl = {
      "vm.dirty_bytes" = 256 * 1024 * 1024;
      "vm.dirty_background_bytes" = 64 * 1024 * 1024;
    };

    assertions = [
      {
        assertion = config.caos.cogletRunner.enable -> config.caos.runner.nixSlots == 0;
        message = "A machine that runs coglets takes no nix jobs: set caos.runner.nixSlots = 0.";
      }
    ];
    systemd.slices.coglets = lib.mkIf config.caos.cogletRunner.enable {
      # The containers are in system.slice, which has 100.
      sliceConfig.CPUWeight = 1000;
    };

    systemd.timers.caos-shrink = {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnActiveSec = "5min";
        OnUnitActiveSec = "1min";
        AccuracySec = "5s";
      };
    };
    systemd.services.caos-runner = staysEnded;
    systemd.services.caos-nix-runner = lib.mkIf (config.caos.runner.nixSlots > 0) staysEnded;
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
        # When the others last had no room, the mark of a machine that leaves, and of one
        # that leaves because its disk is full.
        needed=/run/caos-shrink/needed
        leaving=/run/caos-shrink/leaving
        full=/run/caos-shrink/full
        if [ ! -e "$needed" ]; then touch "$needed"; fi

        metadata() {
          local token
          token=$(curl -sf -X PUT http://169.254.169.254/latest/api/token \
            -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')
          curl -sf -H "X-aws-ec2-metadata-token: $token" "http://169.254.169.254/latest/meta-data/$1"
        }
        runners=(caos-runner${lib.optionalString (config.caos.runner.nixSlots > 0) " caos-nix-runner"})
        runs() { systemctl is-active --quiet "$1"; }
        # Whether one of them still runs.
        any_runs() { runs caos-runner || runs caos-nix-runner; }
        drain() {
          for runner in "''${runners[@]}"; do
            if runs "$runner"; then docker kill --signal USR1 "$runner" >/dev/null; fi
          done
        }
        stay() {
          aws ec2 delete-tags --resources "$1" --tags Key=caos-leaving
          touch "$needed"
          rm -f "$leaving" "$full"
          for runner in "''${runners[@]}"; do
            if runs "$runner"; then
              docker kill --signal USR2 "$runner" >/dev/null
            else
              systemctl start --no-block "$runner"
            fi
          done
        }

        # The slots of the whole server, a line "<free> <busy> <jobs that wait> <slots
        # here>" for each kind of job that runs here. Nothing if the server cannot be
        # asked, or no runner runs here.
        slots=
        for runner in "''${runners[@]}"; do
          if ! runs "$runner"; then continue; fi
          gateway=$(docker inspect --format '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$runner")
          if pools=$(curl -sf --max-time 20 -H @- "http://$gateway/runner/pools" -H 'Host: caos-server' \
            <<<"Authorization: Bearer $(cat /run/caos-runner-token)"); then
            slots=$(jq -r '.pools as $pools
              | ["linux", ${toString config.caos.runner.slots}], ["linux-nix", ${toString config.caos.runner.nixSlots}]
              | . as [$name, $here] | [$pools[] | select(.pool == $name)]
              | "\(map(.idle_slots) | add // 0) \(map(.busy_slots) | add // 0) \(map(.queued_jobs) | add // 0) \($here)"' <<<"$pools")
          fi
          break
        done

        if [ -e "$leaving" ]; then
          me=$(metadata instance-id)
          if any_runs; then
            while read -r free _ waiting _; do
              if [ ! -e "$full" ] && [ "$waiting" -gt 0 ] && [ "$free" -eq 0 ]; then
                echo "$waiting job(s) wait: staying"
                stay "$me"
                exit 0
              fi
            done <<<"''${slots:-0 0 0 0}"
            drain
            exit 0
          fi
          echo "all jobs done: leaving"
          fewer=--should-decrement-desired-capacity
          if [ -e "$full" ]; then fewer=--no-should-decrement-desired-capacity; fi
          if ! aws autoscaling terminate-instance-in-auto-scaling-group \
            --instance-id "$me" "$fewer" >/dev/null; then
            stay "$me"
            exit 1
          fi
          exit 0
        fi

        disk=$(df --output=pcent /var/lib/docker | tail -n 1 | tr -dc 0-9)
        if [ "$disk" -ge ${toString cfg.fullDiskPercent} ]; then
          me=$(metadata instance-id)
          echo "the disk is $disk % full: taking no more jobs, another machine follows"
          aws ec2 create-tags --resources "$me" --tags "Key=caos-leaving,Value=$(date -u +%FT%TZ)"
          touch "$full" "$leaving"
          drain
          exit 0
        fi

        workers=$(docker ps -q --filter label=caos.runnerd.owner | wc -l)
        # In hundredths of a processor, over 15 minutes. The jobs are spread out, so the
        # other machines are as busy.
        read -r _ _ load _ </proc/loadavg
        load=$((10#''${load/./}))
        if [ -n "$slots" ]; then
          while read -r free busy waiting here; do
            others=$((free + busy > here ? free + busy - here : 0))
            if [ $(((busy + waiting) * 100)) -gt $((others * ${toString cfg.fullPercent})) ]; then
              touch "$needed"
            fi
            if [ "$others" -gt 0 ] \
              && [ $((load * (free + busy))) -gt $(($(nproc) * others * ${toString cfg.fullPercent})) ]; then
              touch "$needed"
            fi
          done <<<"$slots"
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
        drain
      '';
    };
  };
}
