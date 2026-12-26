# caosd-fork: this fork's own server, on one EC2 machine of its own.
#
#   nix run github:softmax-universe/daveey-caos/<rev>#deploy-caosd-fork
#
# It is caosd-prod's stack with everything that ties that host to production
# taken off, so that neither machine can disturb the other:
#
#  - no Datadog: the tags in base.nix would put it under production's monitors;
#  - no binary cache of the production account, which this host cannot read;
#  - it also runs jobs itself, beside the runners that hold its tickets
#    (stack/serve, CAOS_STACK_RUNNER_TICKETS). The redis ticket has no password
#    behind it: only hosts that run containers get it.
#
# The server's own ticket is made on this host. A data volume copied from
# another server must lose that server's `iroh`, `iroh-runner` directories
# before the first start (README.md), or two servers answer to one identity.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  docker = "${config.virtualisation.docker.package}/bin/docker";
  # Cogora's refs: knowing one gives access, so the server must list none
  # (cogora, `cogorad runtime`, refuses a server that does). Git can then neither
  # fetch them by name nor push to them; `/ref` still reads and writes them.
  hidden = "refs/cogora/";
  hideRefs = pkgs.writeShellScript "caosd-hide-refs" ''
    set -eu
    repo_git() { ${docker} exec caos-stack git --git-dir=/state/git "$@"; }
    if ! repo_git config --fixed-value --get transfer.hideRefs ${hidden} > /dev/null; then
      repo_git config --add transfer.hideRefs ${hidden}
    fi
    # Without a ref below it, anyone with a ticket can create a ref named
    # `refs/cogora` itself, and git then refuses every ref below. So one ref stays
    # there for good. Its name is random like the others and is not printed.
    if [ -z "$(repo_git for-each-ref --count=1 '${hidden}private/placeholder-*')" ]; then
      tree=$(repo_git hash-object -t tree -w /dev/null)
      commit=$(repo_git -c user.name=caos -c user.email=caos@localhost \
        commit-tree -m "placeholder: keeps refs/cogora a directory; do not delete" "$tree")
      id=$(${pkgs.coreutils}/bin/od -An -N16 -tx1 /dev/urandom | ${pkgs.coreutils}/bin/tr -d ' \n')
      repo_git update-ref "${hidden}private/placeholder-$id" "$commit" ""
    fi
  '';
  # Made here once and kept with the stack's state. `CAOS_RUNNER_TOKEN=…`, one line.
  tokenFile = "/data/caos/runner-token.env";
  # The server's endpoints reach their relay, which runs here, by the public address
  # in the tickets. Out through the gateway and back in, all that a runner gets by
  # way of the relay would be paid for twice more.
  selfChain = "CAOS-SELF";
  selfRemove = ''
    iptables -w -t nat -D OUTPUT -j ${selfChain} 2>/dev/null || true
    iptables -w -t nat -D PREROUTING -i docker0 -j ${selfChain} 2>/dev/null || true
    iptables -w -t nat -D PREROUTING -i br-+ -j ${selfChain} 2>/dev/null || true
    iptables -w -t nat -F ${selfChain} 2>/dev/null || true
    iptables -w -t nat -X ${selfChain} 2>/dev/null || true
  '';
  self = "-d ${config.caos.advertiseAddress}/32";
in
{
  imports = [
    ../caosd/configuration.nix
    # How many jobs wait, which is what adds runner machines.
    ../runner-fork/queue-metric.nix
    ./disk-metric.nix
    ./offsite.nix
    ./pack.nix
  ];

  caos.datadog.enable = false;

  # caosd-prod's autoscaling signal. The runners here follow queue-metric.nix, and
  # this machine's role may not write to that namespace: it would fail every minute.
  systemd.timers.caos-runner-slots.wantedBy = lib.mkForce [ ];

  nix.settings.substituters = lib.mkForce [ "https://cache.nixos.org" ];

  # What this machine and its containers send to its public address stays here.
  networking.firewall = {
    extraCommands = ''
      ${selfRemove}
      iptables -w -t nat -N ${selfChain}
      iptables -w -t nat -A ${selfChain} ${self} -p tcp --dport ${toString config.caos.relay.port} -j REDIRECT
      iptables -w -t nat -A ${selfChain} ${self} -p udp --dport ${toString config.caos.irohPort} -j REDIRECT
      iptables -w -t nat -I OUTPUT 1 -j ${selfChain}
      iptables -w -t nat -I PREROUTING 1 -i docker0 -j ${selfChain}
      iptables -w -t nat -I PREROUTING 1 -i br-+ -j ${selfChain}
    '';
    extraStopCommands = selfRemove;
  };

  # The `server` runner ticket reaches the job queue, and Cogora has one too. Only
  # who also has this token is handed jobs, with the secrets in them. Runners on
  # other machines read it from Secrets Manager (prod/README.md).
  systemd.services.caosd-runner-token = {
    description = "Make the token that runners show to get jobs";
    requiredBy = [ "caosd.service" ];
    before = [ "caosd.service" ];
    unitConfig.RequiresMountsFor = dirOf tokenFile;
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
      UMask = "0077";
    };
    script = ''
      set -euo pipefail
      if [ ! -s ${tokenFile} ]; then
        token=$(${pkgs.openssl}/bin/openssl rand -hex 32)
        printf 'CAOS_RUNNER_TOKEN=%s\n' "$token" > ${tokenFile}.new
        mv ${tokenFile}.new ${tokenFile}
      fi
    '';
  };

  systemd.services.caosd = {
    # Missing or unreadable, and the server does not start.
    serviceConfig.EnvironmentFile = tokenFile;
    environment = {
      CAOS_RUNNER_SLOTS = lib.mkForce "9";
      CAOS_STACK_NIX_SLOTS = lib.mkForce "3";
      # An idle resident worker must not keep a runner machine from leaving.
      CAOS_OWNER_IDLE_MAX_SECS = "3600";
      # The Macs' pools, so that `/runner/pools` shows them by name.
      CAOS_KNOWN_HOST_PROFILES = lib.concatMapStringsSep "," (p: "host://daveey/darwin-arm64/${p}") [
        "xcode"
        "gui"
        "macbook"
        "iphone-paired"
      ];
      # Docker publishes ports past the host's firewall. Neither has any
      # authentication, so both stay on this machine.
      CAOS_HTTP_PUBLISH = "127.0.0.1:9090:80";
      CAOS_REGISTRY_PUBLISH = "127.0.0.1:5000:5000";
    };
    # A server that would list these refs must not count as started.
    serviceConfig.ExecStartPost = hideRefs;
  };
}
