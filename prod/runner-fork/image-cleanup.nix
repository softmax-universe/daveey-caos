# Removes the images that no container uses, once the disk is well filled. Every new
# version of a worker is another image, and nothing else removes the old ones: about 10 GB
# an hour on a busy machine.
#
# Only then, and not by age: an image's date is when it was made, which for these is 1970,
# and docker does not say when one was last used. A job whose image is gone pulls it again.
{ config, pkgs, ... }:
{
  systemd.timers.caos-image-cleanup = {
    wantedBy = [ "timers.target" ];
    timerConfig = {
      OnActiveSec = "10min";
      OnUnitActiveSec = "10min";
    };
  };
  systemd.services.caos-image-cleanup = {
    description = "Remove unused images when the disk is over 60 % full";
    path = [
      config.virtualisation.docker.package
      pkgs.coreutils
    ];
    serviceConfig.Type = "oneshot";
    script = ''
      set -euo pipefail
      used() { df --output=pcent /var/lib/docker | tail -n 1 | tr -dc 0-9; }
      before=$(used)
      if [ "$before" -le 60 ]; then exit 0; fi
      docker image prune --all --force | tail -n 1
      echo "disk: $before % full before, $(used) % after"
    '';
  };
}
