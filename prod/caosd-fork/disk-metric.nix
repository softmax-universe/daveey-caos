# How full the data disk is, every five minutes, as CloudWatch metric
# `daveey-caos DataDiskUsedPercent`; `create.sh watch` makes the alarm on it. Nothing
# removes objects from the store, so the disk only fills.
#
# The larger of space and inodes: every object is a file of its own, and a disk of
# small files runs out of inodes first.
{ pkgs, ... }:
{
  systemd.timers.caos-disk-metric = {
    wantedBy = [ "timers.target" ];
    timerConfig.OnCalendar = "*:0/5";
  };
  systemd.services.caos-disk-metric = {
    description = "Report how full the data disk is to CloudWatch";
    path = [
      pkgs.awscli2
      pkgs.gawk
    ];
    serviceConfig = {
      Type = "oneshot";
      DynamicUser = true;
      TimeoutStartSec = 60;
    };
    script = ''
      set -euo pipefail
      used=$(df --output=pcent,ipcent /data | awk 'NR == 2 { print ($1 + 0 > $2 + 0) ? $1 + 0 : $2 + 0 }')
      aws cloudwatch put-metric-data --region us-west-2 --namespace daveey-caos \
        --metric-name DataDiskUsedPercent --unit Percent --value "$used"
    '';
  };
}
