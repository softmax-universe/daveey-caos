# The tickets name the server by its public address. Its runner machines are in its
# subnet (tofu/main.tf), but AWS charges for traffic to a public address in both
# directions, also between two machines side by side. So they send it to the private
# address instead: the client endpoint and the relay, the two ports the server has open.
{
  config,
  pkgs,
  ...
}:
{
  systemd.services.caos-server-address = {
    description = "Reach the caos server at its private address";
    wantedBy = [ "multi-user.target" ];
    after = [ "network-online.target" ];
    wants = [ "network-online.target" ];
    # A runner whose connection exists already would keep the public address. It is not
    # required: without this a runner works too.
    before = [
      "caos-runner.service"
      "caos-nix-runner.service"
      "coglet-placement.service"
    ];
    path = [
      pkgs.awscli2
      pkgs.iptables
    ];
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
      Restart = "on-failure";
      RestartSec = 30;
    };
    script = ''
      set -euo pipefail
      # The server under either of the names it can have (prod/caosd-fork/create.sh).
      servers=$(aws ec2 describe-instances --region ${config.caos.secretsRegion} \
        --filters Name=tag:Name,Values=caosd-fork,daveey-caos Name=instance-state-name,Values=running \
        --query 'Reservations[].Instances[].[PublicIpAddress,PrivateIpAddress]' --output text)
      read -r public private <<<"$servers"
      if [ "$(wc -l <<<"$servers")" -ne 1 ] || [ -z "$private" ] || [ "$public" = None ]; then
        echo "not one server with a public address" >&2
        exit 1
      fi
      nat() { iptables -w -t nat "$@"; }
      nat -N caos-server 2>/dev/null || nat -F caos-server
      nat -A caos-server -d "$public" -p udp --dport 11204 -j DNAT --to-destination "$private"
      nat -A caos-server -d "$public" -p tcp --dport 80 -j DNAT --to-destination "$private"
      # What containers send, and what the machine itself sends.
      for chain in PREROUTING OUTPUT; do
        nat -C "$chain" -j caos-server 2>/dev/null || nat -I "$chain" -j caos-server
      done
      echo "the caos server is at $private"
    '';
  };
}
