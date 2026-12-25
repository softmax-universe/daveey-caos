# Fills the nix store of a new machine's jobs from the private cache (cache.nix), before
# its nix runner starts. With an empty one the first build compiles the dependencies of
# the caos workspace and the cargo image: 12 to 14 minutes, during which its slots are
# taken. The machine that fills the cache says which paths those are (tofu/cache.tf).
#
# Only paths that carry the cache's signature are taken over. A copy of another
# machine's store would be quicker to make, but it says nothing about who built what,
# and nix jobs run as root in it.
{
  config,
  pkgs,
  ...
}:
{
  systemd.services.caos-store-fill = {
    description = "Fill the nix store of the jobs from the cache";
    wantedBy = [ "multi-user.target" ];
    after = [
      "docker.service"
      "network-online.target"
    ];
    requires = [ "docker.service" ];
    wants = [ "network-online.target" ];
    # Not required: with an empty store a build is only slow.
    before = [ "caos-nix-runner.service" ];
    path = [
      config.nix.package
      config.virtualisation.docker.package
      pkgs.awscli2
    ];
    environment.HOME = "/root";
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
      RuntimeDirectory = "caos-store-fill";
      TimeoutStartSec = "10min";
    };
    script = ''
      set -euo pipefail
      # The name that runnerd gives the volume of /mounted-nix (`volume_name`).
      volume=$(docker volume create caos-vol-mounted-nix)
      dir=$(docker volume inspect --format '{{.Mountpoint}}' "$volume")
      # In use already: it has more than the cache, and a job may be running in it.
      if [ -e "$dir/var/nix/db/db.sqlite" ]; then exit 0; fi

      region=${config.caos.secretsRegion}
      bucket=daveey-caos-767406518141
      revisions=$(aws ssm get-parameter --region "$region" \
        --name /daveey-caos/core-revisions --query Parameter.Value --output text)
      if [ "$revisions" = unset ]; then exit 0; fi
      # Asked once for the sign-in, as in tofu/main.tf.
      credentials=$(aws configure export-credentials --format env)
      eval "$credentials"
      for revision in $revisions; do
        aws s3 cp --region "$region" --only-show-errors "s3://$bucket/core/$revision" - \
          >> "$RUNTIME_DIRECTORY/paths"
      done
      nix copy --extra-experimental-features nix-command \
        --from "s3://$bucket?region=$region" \
        --to "local?store=/nix/store&real=$dir/store&state=$dir/var/nix&log=$dir/var/log/nix" \
        --stdin < "$RUNTIME_DIRECTORY/paths"
    '';
  };
}
