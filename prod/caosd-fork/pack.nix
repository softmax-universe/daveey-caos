# Puts the old single files of the git store into packs every hour (pack.sh), so that
# the disk fills more slowly. A run that fails shows as a failed unit and is the last one,
# until someone has looked and made `pack-allowed` again.
{ pkgs, ... }:
{
  systemd.timers.caos-pack = {
    wantedBy = [ "timers.target" ];
    # Often, so that few single files lie around: offsite.sh looks at each of them every
    # half minute. Between the hourly snapshots.
    timerConfig.OnCalendar = "*:20";
  };
  systemd.services.caos-pack = {
    description = "Pack the old objects of the Chaos server's git store";
    unitConfig = {
      RequiresMountsFor = "/data/caos";
      # The second is made by hand: a host packs only once someone has decided so.
      ConditionPathExists = [
        "/data/caos/stack/git/objects"
        "/data/caos/pack-allowed"
      ];
    };
    path = [
      pkgs.diffutils
      pkgs.findutils
      pkgs.gitMinimal
      pkgs.gnugrep
      pkgs.gnused
      pkgs.util-linux
    ];
    # On the disk of the system: why, pack.sh says.
    environment.PACK_WORK = "/var/lib/caos-pack/build";
    serviceConfig = {
      Type = "oneshot";
      ExecStart = "${pkgs.runtimeShell} ${./pack.sh} /data/caos/stack/git";
      # With "+" because only this may write there.
      ExecStopPost = "+${pkgs.writeShellScript "caos-pack-after" ''
        if [ "$SERVICE_RESULT" != success ] && [ -e /data/caos/pack-allowed ]; then
          ${pkgs.coreutils}/bin/mv /data/caos/pack-allowed /data/caos/pack-stopped
          echo "caos-pack: failed ($SERVICE_RESULT), no more runs until pack-allowed is back" >&2
        fi
      ''}";
      StateDirectory = "caos-pack";
      StateDirectoryMode = "0700";
      # The server comes first. The disk has no scheduler that would know what is idle, so
      # reads have a limit. A limit on writes would make the server wait for them.
      Nice = 19;
      IOReadIOPSMax = "/data/caos/stack 1000";
      MemoryMax = "4G";
      TimeoutStartSec = "6h";
      NoNewPrivileges = true;
      ProtectSystem = "strict";
      ProtectHome = true;
      PrivateTmp = true;
      ReadWritePaths = [ "/data/caos/stack" ];
    };
  };
}
