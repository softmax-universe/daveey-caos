# caosd-fork: this fork's own server, on one EC2 machine of its own.
#
#   nix run github:softmax-universe/daveey-caos/<rev>#deploy-caosd-fork
#
# It is caosd-prod's stack with everything that ties that host to production
# taken off, so that neither machine can disturb the other:
#
#  - no Datadog: the tags in base.nix would put it under production's monitors;
#  - no binary cache of the production account, which this host cannot read;
#  - no runner tickets: it runs its jobs itself, and no other machine's runner
#    reaches its registry or its redis.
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
  # Coglets' refs: knowing one gives access, so the server must list none
  # (cogora, `cogorad runtime`, refuses a server that does).
  hidden = "refs/cogora/private/";
  hideRefs = pkgs.writeShellScript "caosd-hide-refs" ''
    set -eu
    repo_git() { ${docker} exec caos-stack git --git-dir=/state/git "$@"; }
    if ! repo_git config --fixed-value --get transfer.hideRefs ${hidden} > /dev/null; then
      repo_git config --add transfer.hideRefs ${hidden}
    fi
  '';
in
{
  imports = [ ../caosd/configuration.nix ];

  caos.datadog.enable = false;

  nix.settings.substituters = lib.mkForce [ "https://cache.nixos.org" ];

  # Clients and the relay only.
  networking.firewall.allowedUDPPorts = lib.mkForce [ config.caos.irohPort ];

  systemd.services.caosd = {
    environment = {
      CAOS_RUNNER_TICKETS = lib.mkForce "no";
      CAOS_RUNNER_SLOTS = lib.mkForce "6";
      CAOS_STACK_NIX_SLOTS = lib.mkForce "2";
      # Docker publishes ports past the host's firewall. Neither has any
      # authentication, so both stay on this machine.
      CAOS_HTTP_PUBLISH = "127.0.0.1:9090:80";
      CAOS_REGISTRY_PUBLISH = "127.0.0.1:5000:5000";
    };
    # A server that would list these refs must not count as started.
    serviceConfig.ExecStartPost = hideRefs;
  };
}
