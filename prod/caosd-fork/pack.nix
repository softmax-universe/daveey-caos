# Puts the old single files of the git store into packs every three hours (pack.sh), so that
# the disk fills more slowly. A failed run changes nothing and shows as a failed unit.
{ pkgs, ... }:
{
  systemd.timers.caos-pack = {
    wantedBy = [ "timers.target" ];
    # Often, so that few single files lie around: offsite.sh looks at each of them every
    # half minute. Between the hourly snapshots.
    timerConfig.OnCalendar = "00/3:10";
  };
  systemd.services.caos-pack = {
    description = "Pack the old objects of the Chaos server's git store";
    unitConfig = {
      RequiresMountsFor = "/data/caos";
      ConditionPathExists = "/data/caos/stack/git/objects";
    };
    path = [
      pkgs.diffutils
      pkgs.findutils
      pkgs.gitMinimal
      pkgs.gnugrep
      pkgs.gnused
      pkgs.util-linux
    ];
    serviceConfig = {
      Type = "oneshot";
      ExecStart = "${pkgs.runtimeShell} ${./pack.sh} /data/caos/stack/git";
      # The server comes first.
      Nice = 19;
      IOSchedulingClass = "idle";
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
