# A runner-prod host: compute for caosd-prod, on another machine.
#
# Apply it with
#
#   sudo nixos-rebuild switch --refresh --flake github:softmax-universe/caos#runner-prod
#
# A bare rebuild works, as for the watchdog: nothing here is per-machine. The
# server is named by three tickets in Secrets Manager, not by an address, so
# every runner host is the same config and the server can move without one.
#
# THE SHAPE IS caosd-prod's, MINUS THE SERVER. There, one container on
# `caos-net` carries the names `caos-server`, `caos-registry` and `caos-redis`,
# runs runnerd, and runnerd's workers join the same network and use those names.
# Here one container does the same, except that behind each name is
# `iroh-vhost pin`, splicing to that service's endpoint on the server
# (stack/serve, CAOS_STACK_RUNNER_TICKETS):
#
#   caos-server:80        -> the server        (runnerd's polls, workers' API)
#   caos-registry:5000    -> the registry      (workers push here)
#   caos-redis:6379       -> redis             (workers' own cache)
#   127.0.0.1:5000 (host) -> the registry      (dockerd pulls `localhost:5000/...`)
#
# so neither runnerd, its workers, nor the image refs the server hands out can
# tell which machine they are on.
#
# runnerd has to be IN that container, not a host unit: it resolves
# CAOS_SERVER_URL to an address once and hands the address to every worker
# (rust/crates/runnerd, `as_address`), so it must resolve `caos-server` the way
# the workers do, through the network's DNS.

{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.caos.runner;
  services = [
    "server"
    "registry"
    "redis"
  ];
  secretFile = service: "/run/caos-secrets/runner-ticket-${service}";
  # runnerd takes the token only from a file that nobody else can read, and
  # caos-secrets writes its files 0440.
  tokenFile = "/run/caos-runner-token";

  # There while the host leaves its autoscaling group (caos-runner-drain below).
  drainingMark = "/run/caos-runner-draining";

  # PID 1 of the container. Either member exiting takes the container down, and
  # the unit's Restart= brings it back: a runner whose gateway has died would
  # poll nothing and look idle, which is the failure worth being loud about.
  entrypoint = pkgs.writeShellScript "caos-runner" ''
    set -euo pipefail
    ${cfg.irohVhost}/bin/iroh-vhost pin \
      0.0.0.0:80=/tickets/server \
      0.0.0.0:5000=/tickets/registry \
      0.0.0.0:6379=/tickets/redis &
    gateway=$!
    ${cfg.runnerd}/bin/runnerd &
    runner=$!
    trap 'kill "$gateway" "$runner" 2>/dev/null; wait; exit 0' TERM INT
    # Take no more jobs and exit once the running ones are done (runnerd, DRAINING).
    trap 'kill -USR1 "$runner"' USR1
    # Take jobs again after all.
    trap 'kill -USR2 "$runner"' USR2
    status=0
    # A trap ends `wait` too, so only a member that is gone counts.
    while kill -0 "$gateway" 2>/dev/null && kill -0 "$runner" 2>/dev/null; do
      status=0
      wait -n || status=$?
    done
    echo "caos-runner: a member exited ($status); taking the container down" >&2
    exit 1
  '';

  image = pkgs.dockerTools.buildLayeredImage {
    name = "caos-runner";
    contents = [
      pkgs.bash
      pkgs.coreutils
      pkgs.cacert
      # runnerd starts workers with `docker run` on the host engine, through
      # the socket mounted below.
      (pkgs.docker-client.override {
        buildxSupport = false;
        composeSupport = false;
      })
    ];
    extraCommands = "mkdir -p tmp && chmod 1777 tmp";
    config = {
      Entrypoint = [ "${entrypoint}" ];
      Env = [
        "PATH=/bin"
        "SSL_CERT_FILE=/etc/ssl/certs/ca-bundle.crt"
        # The same values the stack gives its own runnerd on caosd-prod
        # (flake.nix, `caosd up`), because these names resolve to the same
        # services here.
        "CAOS_SERVER_URL=http://caos-server"
        "CAOS_WORKER_REDIS_ADDR=caos-redis:6379"
        "CAOS_DOCKER_NETWORK=caos-net"
        "CAOS_RUNNER_SOCKET=/var/run/docker.sock"
        "CAOS_RUNNER_SLOTS=${toString cfg.slots}"
      ]
      # Only when set, so a plain runner's image (and its hash) is unchanged.
      ++ lib.optional (cfg.require != "") "CAOS_RUNNER_REQUIRE=${cfg.require}"
      ++ lib.optional cfg.token "CAOS_RUNNER_TOKEN_FILE=/tickets/token";
    };
  };
  imageRef = "${image.imageName}:${image.imageTag}";

  # Start one runner container, on a network of its own.
  startScript =
    {
      name,
      network,
      options ? [ ],
    }:
    pkgs.writeShellScript "${name}-start" (
      ''
        set -euo pipefail
        if ! docker image inspect ${imageRef} >/dev/null 2>&1; then
          docker load < ${image}
        fi
        docker network inspect ${network} >/dev/null 2>&1 || docker network create ${network} >/dev/null
        docker rm -f ${name} >/dev/null 2>&1 || true
        # Every worker on this network is an orphan once the runner that started it
        # is gone: its runnerd's owner label names a container that no longer
        # exists, so no later runnerd reaps it. caosd up does the same, for the same
        # reason; here the whole network is the runner's, so all of them go.
        mapfile -t orphans < <(docker ps -aq --filter label=caos.runnerd.owner --filter network=${network})
        if [ "''${#orphans[@]}" -gt 0 ]; then
          echo "${name}: removing ''${#orphans[@]} orphaned worker(s)" >&2
          docker rm -f "''${orphans[@]}" >/dev/null
        fi
      ''
      + lib.optionalString cfg.token ''
        install -m 0400 ${secretFile "token"} ${tokenFile}
      ''
      + ''
        exec docker run --name ${name} \
          --network ${network} \
          --network-alias caos-server \
          --network-alias caos-registry \
          --network-alias caos-redis \
          ${lib.concatStringsSep " " options} \
          -v /var/run/docker.sock:/var/run/docker.sock \
          ${lib.concatMapStringsSep " " (s: "-v ${secretFile s}:/tickets/${s}:ro") services} \
          ${lib.optionalString cfg.token "-v ${tokenFile}:/tickets/token:ro "}${imageRef}
      ''
    );

  start = startScript {
    name = "caos-runner";
    network = "caos-net";
    options = [ "-p 127.0.0.1:5000:5000" ];
  };
  # The same image: only what the jobs must carry, and how many, differ.
  startNix = startScript {
    name = "caos-nix-runner";
    network = "caos-nix-net";
    options = [
      "-e CAOS_RUNNER_REQUIRE=required-nix=true"
      "-e CAOS_RUNNER_SLOTS=${toString cfg.nixSlots}"
      "-e CAOS_DOCKER_NETWORK=caos-nix-net"
    ];
  };

  service = name: script: {
    wantedBy = [ "multi-user.target" ];
    after = [
      "docker.service"
      "caos-secrets.service"
      "network-online.target"
    ];
    requires = [
      "docker.service"
      "caos-secrets.service"
    ];
    wants = [ "network-online.target" ];
    path = [ config.virtualisation.docker.package ];
    serviceConfig = {
      ExecStart = script;
      ExecStop = "${config.virtualisation.docker.package}/bin/docker stop ${name}";
      Restart = "always";
      RestartSec = 10;
      # The first start loads the image.
      TimeoutStartSec = "10min";
    };
    # A runner that cannot start is retried forever, as caosd is.
    unitConfig.StartLimitIntervalSec = 0;
  };
in
{
  imports = [
    ../base.nix
    ../docker.nix
  ];

  options.caos.runner = {
    runnerd = lib.mkOption {
      type = lib.types.package;
      description = "The runnerd build (bin/runnerd). Supplied by the flake so the host runs THIS revision.";
    };
    irohVhost = lib.mkOption {
      type = lib.types.package;
      description = "The iroh-vhost build whose `pin` reaches the server's services.";
    };
    ticketPrefix = lib.mkOption {
      type = lib.types.str;
      default = "caos/runner-ticket";
      description = "Where Secrets Manager has the three tickets: `<prefix>/<server|registry|redis>`. They decide which server this host works for.";
    };
    token = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Whether the server asks its runners for a token (CAOS_RUNNER_TOKEN). It is then the secret `<ticketPrefix>/token`.";
    };
    slots = lib.mkOption {
      type = lib.types.ints.positive;
      default = 8;
      description = "Concurrent workers on this host (CAOS_RUNNER_SLOTS).";
    };
    nixSlots = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = 0;
      description = ''
        Concurrent nix jobs on this host, beside `slots`. A second runner takes them,
        with the persistent volumes that only nix jobs get, on this host's own disk.
        For a host that is not a nix runner alone (`require`, prod/nix).
      '';
    };
    namePrefix = lib.mkOption {
      type = lib.types.str;
      default = "runner";
      description = ''
        Prefix of this host's `name:` Datadog tag, which is `<prefix>-<8 hex of
        its instance id>` (runner-0f17cdcf). The host itself stays named by its
        instance id, so metric history and monitors are unchanged.
      '';
    };
    autoscaled = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        This host is in the runner-prod autoscaling group, and drains before the
        group terminates it (caos-runner-drain; prod/README.md, "Autoscaling").
      '';
    };
    require = lib.mkOption {
      type = lib.types.str;
      default = "";
      description = ''
        Args a job must carry to run here (CAOS_RUNNER_REQUIRE). Empty is a plain
        runner. `required-nix=true` makes this a nix runner, the only kind that
        grants persistent volumes (prod/nix).
      '';
    };
  };

  config = {
    # The tickets, from `caosd runner-ticket <service>` on the server, put in
    # Secrets Manager by hand once (prod/README.md).
    caos.secrets = lib.listToAttrs (
      map (s: lib.nameValuePair "runner-ticket-${s}" { secretId = "${cfg.ticketPrefix}/${s}"; }) (
        services ++ lib.optional cfg.token "token"
      )
    );

    # EVERY RUNNER HOST IS NAMED runner-prod (one config), so the agent must
    # not report that name, or Datadog folds all of them into one host and
    # the per-host monitors see one. It reports the instance id instead,
    # written before it starts; `role:runner-prod` still groups them.
    services.datadog-agent.hostname = lib.mkForce null;
    services.datadog-agent.extraConfig.hostname_file = "/run/caos-instance-id";
    systemd.services.caos-instance-id = lib.mkIf config.caos.datadog.enable {
      description = "Write this instance's EC2 id for the Datadog agent's hostname";
      wantedBy = [ "multi-user.target" ];
      before = [ "datadog-agent.service" ];
      requiredBy = [ "datadog-agent.service" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      path = [ pkgs.curl ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
      };
      script = ''
        token=$(curl -sf -X PUT http://169.254.169.254/latest/api/token \
          -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')
        curl -sf -H "X-aws-ec2-metadata-token: $token" \
          http://169.254.169.254/latest/meta-data/instance-id > /run/caos-instance-id
        # The agent's tags are this host's static ones plus a name made from the
        # instance id. DD_TAGS carries all of them, so it is right whether the
        # agent lets the variable replace the config's tags or add to them.
        printf 'DD_TAGS="%s name:%s-%s"\n' '${lib.concatStringsSep " " config.services.datadog-agent.tags}' \
          '${cfg.namePrefix}' "$(cut -c3-10 /run/caos-instance-id)" > /run/caos-instance-tags
      '';
    };
    systemd.services.datadog-agent = lib.mkIf config.caos.datadog.enable {
      serviceConfig.EnvironmentFile = "/run/caos-instance-tags";
    };
    caos.datadog.dynamicName = true;

    caos.datadog.units = [
      "caos-runner.service"
      "docker.service"
      "amazon-ssm-agent.service"
    ];

    systemd.services.caos-runner = lib.mkMerge [
      (
        service "caos-runner" start
        // {
          description = "caos runner: runnerd and its gateway to caosd-prod";
        }
      )
      # A drained runner exits, and must not be started again on a host that
      # leaves. Not ConditionPathExists: systemd does not look at that when it
      # restarts a unit.
      (lib.mkIf cfg.autoscaled {
        serviceConfig.ExecCondition = "${pkgs.coreutils}/bin/test ! -e ${drainingMark}";
      })
    ];
    systemd.services.caos-nix-runner = lib.mkIf (cfg.nixSlots > 0) (
      service "caos-nix-runner" startNix
      // {
        description = "caos nix runner: takes the jobs that carry required-nix=true";
      }
    );

    users.users.ssm-user.extraGroups = [ "docker" ];

    # Scale-in without losing work (prod/README.md, "Autoscaling"). The group's
    # termination hook holds a host in Terminating:Wait, which instance metadata
    # reports as a target lifecycle state of `Terminated`. A claimed job has no
    # deadline and the server does not notice a dead worker, so a host that
    # vanished with jobs in flight would leave their callers waiting forever.
    # Instead runnerd stops taking jobs and the host waits for its workers.
    # runnerd tells the resident ones (CAOS_RESIDENT=1, an agent's daemon) to
    # leave, and exits after the last. One from an older image does not know the
    # signal; it is stopped once the rest are done, and a lapsed lease fails a
    # job it held instead of hanging it. Then the host tells the group to go on.
    # The names are those of metta's devops/tf/caos/runner.tf; the hook's own
    # timeout terminates the host if this never answers.
    systemd.services.caos-runner-drain = lib.mkIf cfg.autoscaled {
      description = "Drain this runner before its autoscaling group terminates it";
      wantedBy = [ "multi-user.target" ];
      after = [ "caos-runner.service" ];
      path = [
        pkgs.curl
        pkgs.gnugrep
        pkgs.awscli2
        config.systemd.package
        config.virtualisation.docker.package
      ];
      serviceConfig = {
        Restart = "on-failure";
        RestartSec = 30;
      };
      script = ''
        set -euo pipefail
        imds() {
          local token
          token=$(curl -sf -X PUT http://169.254.169.254/latest/api/token \
            -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')
          curl -sf -H "X-aws-ec2-metadata-token: $token" "http://169.254.169.254/latest/meta-data/$1"
        }
        until [ "$(imds autoscaling/target-lifecycle-state)" = Terminated ]; do
          sleep 5
        done
        echo "caos-runner-drain: terminating; taking no more jobs" >&2
        touch ${drainingMark}
        workers() {
          docker ps -q --filter label=caos.runnerd.owner
        }
        resident() {
          local env
          env=$(docker inspect --format '{{range .Config.Env}}{{println .}}{{end}}' "$1")
          [ -n "$(grep -x CAOS_RESIDENT=1 <<<"$env")" ]
        }
        # runnerd ends once it is drained, and its unit with it. Told again each
        # time, because a container that is still starting does not hear it. No
        # worker for two minutes is enough as well: then only resident ones that
        # do not know the signal keep runnerd, not a poll that still brings a job.
        deadline=$((SECONDS + 45 * 60))
        quiet=0
        while [ "$SECONDS" -lt "$deadline" ] && systemctl is-active --quiet caos-runner; do
          docker kill --signal USR1 caos-runner >/dev/null 2>&1 || true
          running=0
          for c in $(workers); do
            if ! resident "$c"; then
              running=$((running + 1))
            fi
          done
          if [ "$running" -eq 0 ]; then
            quiet=$((quiet + 1))
          else
            quiet=0
            echo "caos-runner-drain: $running worker(s) still running" >&2
          fi
          if [ "$quiet" -gt 12 ]; then
            break
          fi
          sleep 10
        done
        left=$(workers)
        if [ -n "$left" ]; then
          echo "caos-runner-drain: stopping $(wc -w <<<"$left") remaining worker(s)" >&2
          docker stop --time 30 $left >/dev/null
        fi
        aws autoscaling complete-lifecycle-action --region us-east-1 \
          --auto-scaling-group-name caos-runner \
          --lifecycle-hook-name caos-runner-drain \
          --instance-id "$(imds instance-id)" \
          --lifecycle-action-result CONTINUE
        echo "caos-runner-drain: drained" >&2
      '';
    };
  };
}
