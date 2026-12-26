# Copies the git store to S3 some seconds after it was written (offsite.sh). The bucket
# and the right to write to it come from `create.sh offsite <bucket>`. The alarm on
# `daveey-caos OffsiteCopyGood` says when copies stop.
{ pkgs, ... }:
let
  # `OFFSITE_TARGET=s3://<bucket>/store` and `OFFSITE_KEY=/data/caos/offsite.key`, made by
  # hand as `create.sh offsite` says. Without it: no copies.
  target = "/data/caos/offsite.env";
in
{
  systemd.services.caos-offsite = {
    description = "Copy the Chaos server's git store to S3";
    wantedBy = [ "multi-user.target" ];
    wants = [ "network-online.target" ];
    after = [ "network-online.target" ];
    unitConfig = {
      RequiresMountsFor = "/data/caos";
      ConditionPathExists = target;
    };
    path = [
      pkgs.age
      pkgs.awscli2
      pkgs.diffutils
      pkgs.e2fsprogs
      pkgs.findutils
      pkgs.gawk
      pkgs.gitMinimal
      pkgs.gnutar
      pkgs.util-linux
      pkgs.zstd
    ];
    environment = {
      AWS_DEFAULT_REGION = "us-west-2";
      OFFSITE_GIT = "/data/caos/stack/git";
      OFFSITE_METRIC = "daveey-caos";
    };
    serviceConfig = {
      EnvironmentFile = target;
      ExecStart = "${pkgs.runtimeShell} ${./offsite.sh} loop";
      Restart = "always";
      RestartSec = 10;
      StateDirectory = "caos-offsite";
      StateDirectoryMode = "0700";
      UMask = "0077";
      # The server comes first.
      Nice = 10;
      IOSchedulingClass = "idle";
      # It reads the store and writes nothing but its own state.
      CapabilityBoundingSet = "CAP_DAC_READ_SEARCH";
      NoNewPrivileges = true;
      ProtectSystem = "strict";
      ProtectHome = true;
      PrivateTmp = true;
    };
  };
}
