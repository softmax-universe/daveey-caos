# coglet-runner: a machine that runs Wasm coglets for the fork's own server. A container
# runner can do it beside its jobs (../runner-fork/configuration.nix, off by default).
#
# Each process, `cogorad runtime` (softmax-universe/cogora, crates/cogorad/src/chaos), is
# a runner of its own and starts no containers, so it needs no docker. All state
# is in Chaos: a machine can be replaced at any time, and the next one continues with
# the same coglets.
#
# The machines are an auto-scaling group that follows the CPU, but the runtimes are a
# fixed set. A runtime's name and secret id say which coglets are its own, and Cogora
# must know it before it gets any, so a new machine cannot bring a new one. Instead the
# machines share the runtimes out (`coglet-placement`): one machine runs them all, and
# each one that joins takes some over. The coglets stay with their runtime and notice
# a short break. Two processes with one name take it from each other, so the machine
# that loses a runtime stops it at once and the one that gains it waits first.
#
# The program is not built here, because cogora is another repository. It is fetched
# at boot by the commit in an SSM parameter, and checked against the digest that the
# same parameter carries. It is an ordinary Linux binary (its Wasm engine has no
# musl build), so nix-ld gives it the loader and the libraries it expects. Starting
# it through ld.so instead would not do: it reads its own executable to say who it is.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.caos.cogletRunner;
  region = config.caos.secretsRegion;
  secret = name: "/run/caos-secrets/${name}";
  binary = "/var/lib/coglet-runner/cogorad";
  # Set on a machine that can run runtimes, so that none goes to one that still boots.
  readyTag = "caos-coglets";

  fetch = pkgs.writeShellScript "coglet-runner-fetch" ''
    set -euo pipefail
    # "<cogora commit> <sha256 of the binary>"
    read -r commit digest < <(aws ssm get-parameter --region ${region} \
      --name ${cfg.releaseParameter} --query Parameter.Value --output text)
    if echo "$digest  ${binary}" | sha256sum --check --status 2>/dev/null; then
      exit 0
    fi
    aws s3 cp --region ${region} --only-show-errors \
      "s3://${cfg.bucket}/cogorad/$commit" ${binary}.new
    echo "$digest  ${binary}.new" | sha256sum --check --status || {
      echo "coglet-runner: cogorad $commit does not have the digest in ${cfg.releaseParameter}" >&2
      exit 1
    }
    chmod 0755 ${binary}.new
    mv ${binary}.new ${binary}
    echo "coglet-runner: cogorad $commit"
  '';

  start = pkgs.writeShellScript "coglet-runner-start" ''
    set -euo pipefail
    CAOS_RUNNER_TOKEN=$(cat "$CREDENTIALS_DIRECTORY/token")
    export CAOS_RUNNER_TOKEN
    while IFS="=" read -r key value || [ -n "$key" ]; do
      case "$key" in
        COGORA_TOKEN | CF_ACCESS_CLIENT_ID | CF_ACCESS_CLIENT_SECRET) export "$key=$value" ;;
      esac
    done <"$CREDENTIALS_DIRECTORY/cogora-login"
    while read -r name id || [ -n "$name" ]; do
      if [ "$name" = "$1" ]; then printf %s "$id" >"$RUNTIME_DIRECTORY/runtime-id"; fi
    done <"$CREDENTIALS_DIRECTORY/runtime-ids"
    if [ ! -s "$RUNTIME_DIRECTORY/runtime-id" ]; then
      echo "coglet-runner: no secret id for the runtime $1" >&2
      exit 1
    fi
    exec ${binary} runtime \
      --server-ticket-file "$CREDENTIALS_DIRECTORY/ticket" \
      --name "$1" \
      --runtime-id-file "$RUNTIME_DIRECTORY/runtime-id" \
      --cogora ${lib.escapeShellArg cfg.cogora} \
      --parallel ${toString cfg.parallel}
  '';

  place = pkgs.writeShellScript "coglet-placement" ''
    set -euo pipefail
    export AWS_DEFAULT_REGION=${region}
    names=(${lib.escapeShellArgs cfg.names})
    gained=/run/coglet-placement

    token=$(curl -sf -X PUT http://169.254.169.254/latest/api/token \
      -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')
    me=$(curl -sf -H "X-aws-ec2-metadata-token: $token" \
      http://169.254.169.254/latest/meta-data/instance-id)
    # Asked once: the group stays the same, and each call takes the coglets' CPU.
    if [ ! -s "$gained/.group" ]; then
      group=$(aws autoscaling describe-auto-scaling-instances --instance-ids "$me" \
        --query 'AutoScalingInstances[0].AutoScalingGroupName' --output text)
      if [ "$group" = None ]; then exit 1; fi
      echo "$group" > "$gained/.group"
    fi
    group=$(< "$gained/.group")

    # The machines that are ready, in the order in which they joined.
    machines=()
    here=
    while read -r _ id; do
      machines+=("$id")
      if [ "$id" = "$me" ]; then here=1; fi
    done < <(aws ec2 describe-instances \
      --filters "Name=tag:aws:autoscaling:groupName,Values=$group" \
      Name=tag-key,Values=${readyTag} Name=instance-state-name,Values=running \
      --query 'Reservations[].Instances[].[LaunchTime,InstanceId]' --output text | sort)
    if [ -z "$here" ]; then
      aws ec2 create-tags --resources "$me" --tags Key=${readyTag},Value=ready
      exit 0
    fi

    # The first machine has every runtime, and each later one takes its share from those
    # with the most. So all machines get the same answer, and one that joins or leaves
    # last moves no more runtimes than it has to.
    owner=()
    count=()
    for i in "''${!names[@]}"; do owner[i]=0; done
    count[0]=''${#names[@]}
    for ((m = 1; m < ''${#machines[@]}; m++)); do
      count[m]=0
      while [ "''${count[m]}" -lt $((''${#names[@]} / (m + 1))) ]; do
        most=0
        for ((k = 1; k < m; k++)); do
          if [ "''${count[k]}" -gt "''${count[most]}" ]; then most=$k; fi
        done
        for ((i = ''${#names[@]} - 1; i >= 0; i--)); do
          if [ "''${owner[i]}" -eq "$most" ]; then break; fi
        done
        owner[i]=$m
        count[most]=$((count[most] - 1))
        count[m]=$((count[m] + 1))
      done
    done

    for i in "''${!names[@]}"; do
      unit="coglet-runner@''${names[i]}.service"
      mark="$gained/''${names[i]}"
      if [ "''${machines[''${owner[i]}]}" != "$me" ]; then
        rm -f "$mark"
        systemctl stop --no-block "$unit"
      elif [ ! -e "$mark" ]; then
        touch "$mark"
      elif [ $(($(date +%s) - $(stat -c %Y "$mark"))) -ge ${toString cfg.settleSeconds} ]; then
        systemctl start --no-block "$unit"
      fi
    done
  '';
in
{
  imports = [ ../base.nix ];

  options.caos.cogletRunner = {
    enable = lib.mkEnableOption "coglet runtimes on this machine";
    names = lib.mkOption {
      type = lib.types.nonEmptyListOf (lib.types.strMatching "[a-z0-9-]+");
      description = "The runtimes' public names, as Cogora knows them (`/user/<handle>/runtimes/<name>`). At least as many as machines.";
    };
    settleSeconds = lib.mkOption {
      type = lib.types.ints.positive;
      default = 45;
      description = "How long a runtime must have been this machine's before it starts here. The machine that had it looks every 10 s, or 30 s if it is of an older version, and its name is free 15 s after it ended.";
    };
    cogora = lib.mkOption {
      type = lib.types.str;
      description = "Where Cogora is, `wss://…`.";
    };
    secretPrefix = lib.mkOption {
      type = lib.types.str;
      description = "Secrets Manager has `<prefix>/<ticket|token|runtime-ids|cogora-login>`. `token` is what the server asks its runners for; `runtime-ids` has a line `<name> <secret id>` for each runtime; `cogora-login` has the lines `COGORA_TOKEN=…`, and `CF_ACCESS_CLIENT_ID=…` and `CF_ACCESS_CLIENT_SECRET=…` for the Cloudflare Access in front of Cogora.";
    };
    releaseParameter = lib.mkOption {
      type = lib.types.str;
      description = "SSM parameter with the cogora commit to run and the binary's sha256.";
    };
    bucket = lib.mkOption {
      type = lib.types.str;
      description = "S3 bucket with the binaries, as `cogorad/<commit>`.";
    };
    parallel = lib.mkOption {
      type = lib.types.ints.positive;
      default = 2;
      description = "Coglets of one runtime that step at the same time.";
    };
  };

  config = lib.mkIf cfg.enable {
    caos.datadog.enable = false;
    programs.nix-ld.enable = true;

    caos.secrets = lib.genAttrs [ "ticket" "token" "runtime-ids" "cogora-login" ] (s: {
      secretId = "${cfg.secretPrefix}/${s}";
    });

    systemd.services.coglet-runner-fetch = {
      description = "Fetch the cogorad that the coglet runtimes run";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      path = [
        pkgs.awscli2
        pkgs.coreutils
      ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = fetch;
        StateDirectory = "coglet-runner";
      };
    };

    # A fetch that failed is tried again by the next run of the timer.
    systemd.timers.coglet-placement = {
      wantedBy = [ "timers.target" ];
      # Not OnUnitActiveSec: that ends for good when a unit that this one requires fails.
      timerConfig = {
        OnCalendar = "*:*:0/10";
        AccuracySec = "1s";
      };
    };
    systemd.services.coglet-placement = {
      description = "Run the coglet runtimes that are this machine's share";
      requires = [
        "caos-secrets.service"
        "coglet-runner-fetch.service"
      ];
      after = [
        "caos-secrets.service"
        "coglet-runner-fetch.service"
      ];
      path = [
        config.systemd.package
        pkgs.awscli2
        pkgs.coreutils
        pkgs.curl
      ];
      serviceConfig = {
        Type = "oneshot";
        ExecStart = place;
        TimeoutStartSec = 60;
        RuntimeDirectory = "coglet-placement";
        RuntimeDirectoryPreserve = true;
      };
    };

    # The group grows by this too (../runner-fork/tofu): coglets that do little fill the
    # memory long before the CPU. The fullest machine counts, so each reports for itself.
    # Beside it, how large the files of its coglets are: how much memory they will need.
    systemd.timers.coglet-memory-metric = {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = "minutely";
        AccuracySec = "1s";
        RandomizedDelaySec = 20;
      };
    };
    systemd.services.coglet-memory-metric = {
      description = "Report memory and size of the coglets to CloudWatch";
      # `coglet-placement` writes it once it knows the machine's group.
      unitConfig.ConditionPathExists = "/run/coglet-placement/.group";
      path = [
        config.systemd.package
        pkgs.awscli2
        pkgs.gawk
      ];
      serviceConfig = {
        Type = "oneshot";
        TimeoutStartSec = 50;
      };
      script = ''
        set -euo pipefail
        used=$(awk '/^MemTotal:/ { all = $2 } /^MemAvailable:/ { free = $2 }
          END { print int(100 * (all - free) / all) }' /proc/meminfo)
        group="Dimensions=[{Name=AutoScalingGroupName,Value=$(< /run/coglet-placement/.group)}]"
        metrics=("MetricName=MemoryUsedPercent,Unit=Percent,Value=$used,$group")

        # Each runtime says it every 5 minutes, from the first turn of a coglet on. An older
        # cogorad does not say it at all: then there is no number rather than a 0.
        files=0
        known=
        for i in ${lib.escapeShellArgs cfg.names}; do
          unit="coglet-runner@$i.service"
          if ! systemctl is-active --quiet "$unit"; then continue; fi
          mib=$(journalctl --unit "$unit" --since "-11 min" --output cat | awk '
            { gsub(/\033\[[0-9;]*m/, "") }
            /size of the coglets/ && match($0, /files_mib=[0-9]+/) {
              last = substr($0, RSTART + 10, RLENGTH - 10)
            }
            END { print last }')
          if [ -n "$mib" ]; then
            files=$((files + mib))
            known=1
          fi
        done
        if [ -n "$known" ]; then
          metrics+=("MetricName=CogletFiles,Unit=Megabytes,Value=$files,$group")
        fi
        aws cloudwatch put-metric-data --region ${region} --namespace daveey-caos/coglets \
          --metric-data "''${metrics[@]}"
      '';
    };

    # Restart one before the kernel starts choosing victims.
    systemd.slices.coglets.sliceConfig.MemoryMax = "85%";
    systemd.services."coglet-runner@" = {
      description = "cogorad runtime %i: Wasm coglets on Chaos";
      # Restarting the fetch, for another cogorad, restarts them all.
      requires = [
        "caos-secrets.service"
        "coglet-runner-fetch.service"
      ];
      after = [
        "caos-secrets.service"
        "coglet-runner-fetch.service"
        "network-online.target"
      ];
      wants = [ "network-online.target" ];
      path = [ pkgs.coreutils ];
      environment = {
        NIX_LD = config.environment.sessionVariables.NIX_LD;
        NIX_LD_LIBRARY_PATH = config.environment.sessionVariables.NIX_LD_LIBRARY_PATH;
        RUST_LOG = "info";
      };
      serviceConfig = {
        ExecStart = "${start} %i";
        LoadCredential = [
          "ticket:${secret "ticket"}"
          "token:${secret "token"}"
          "runtime-ids:${secret "runtime-ids"}"
          "cogora-login:${secret "cogora-login"}"
        ];
        Slice = "coglets.slice";
        RuntimeDirectory = "coglet-runner-%i";
        RuntimeDirectoryMode = "0700";
        DynamicUser = true;
        Restart = "always";
        RestartSec = 5;
        LimitNOFILE = 65536;
        NoNewPrivileges = true;
        PrivateDevices = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        RestrictSUIDSGID = true;
        CapabilityBoundingSet = "";
      };
      # As caosd: a runtime that cannot start is retried forever.
      unitConfig.StartLimitIntervalSec = 0;
    };
  };
}
