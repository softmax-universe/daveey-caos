# coglet-runner: a machine that runs Wasm coglets for the fork's own server.
#
# One process, `cogorad runtime` (softmax-universe/cogora, crates/cogorad/src/chaos).
# It is a runner of its own and starts no containers, so there is no docker here.
# All state is in Chaos: the machine can be replaced at any time, and the next one
# continues with the same coglets.
#
# ONE MACHINE PER IDENTITY. The runtime's name and secret id say which coglets are
# its own, and two processes with one name take it from each other. So the
# auto-scaling group of an identity has exactly one machine: it replaces a dead
# one and adds none. A second runtime is a second identity with its own group.
#
# The program is not built here, because cogora is another repository. It is fetched
# at boot by the commit in an SSM parameter, and checked against the digest that the
# same parameter carries. It is an ordinary Linux binary (its Wasm engine has no
# musl build), so nix-ld gives it the loader and the libraries it expects. Starting
# it through ld.so instead would not do: it reads its own executable to say who it is.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.caos.cogletRunner;
  region = config.caos.secretsRegion;
  secret = name: "/run/caos-secrets/${name}";
  binary = "/var/lib/coglet-runner/cogorad";

  fetch = pkgs.writeShellScript "coglet-runner-fetch" ''
    set -euo pipefail
    # "<cogora commit> <sha256 of the binary>"
    read -r commit digest < <(aws ssm get-parameter --region ${region} \
      --name ${cfg.releaseParameter} --query Parameter.Value --output text)
    if echo "$digest  ${binary}" | sha256sum --check --status 2>/dev/null; then
      exit 0
    fi
    aws s3 cp --region ${region} --only-show-errors \
      "s3://${cfg.bucket}/cogorad/$commit" ${binary}.new
    echo "$digest  ${binary}.new" | sha256sum --check --status || {
      echo "coglet-runner: cogorad $commit does not have the digest in ${cfg.releaseParameter}" >&2
      exit 1
    }
    chmod 0755 ${binary}.new
    mv ${binary}.new ${binary}
    echo "coglet-runner: cogorad $commit"
  '';

  start = pkgs.writeShellScript "coglet-runner-start" ''
    set -euo pipefail
    COGORA_TOKEN=$(cat "$CREDENTIALS_DIRECTORY/cogora-token")
    CAOS_RUNNER_TOKEN=$(cat "$CREDENTIALS_DIRECTORY/token")
    export COGORA_TOKEN CAOS_RUNNER_TOKEN
    exec ${binary} runtime \
      --server-ticket-file "$CREDENTIALS_DIRECTORY/ticket" \
      --name ${lib.escapeShellArg cfg.name} \
      --runtime-id-file "$CREDENTIALS_DIRECTORY/runtime-id" \
      --cogora ${lib.escapeShellArg cfg.cogora} \
      --parallel ${toString cfg.parallel}
  '';
in
{
  imports = [ ../base.nix ];

  options.caos.cogletRunner = {
    name = lib.mkOption {
      type = lib.types.str;
      description = "The runtime's public name, as Cogora knows it (`/user/<handle>/runtimes/<name>`).";
    };
    cogora = lib.mkOption {
      type = lib.types.str;
      description = "Where Cogora is, `wss://…`.";
    };
    secretPrefix = lib.mkOption {
      type = lib.types.str;
      description = "Secrets Manager has `<prefix>/<ticket|token|runtime-id|cogora-token>`. `token` is what the server asks its runners for.";
    };
    releaseParameter = lib.mkOption {
      type = lib.types.str;
      description = "SSM parameter with the cogora commit to run and the binary's sha256.";
    };
    bucket = lib.mkOption {
      type = lib.types.str;
      description = "S3 bucket with the binaries, as `cogorad/<commit>`.";
    };
    parallel = lib.mkOption {
      type = lib.types.ints.positive;
      default = 16;
      description = "Coglets that step at the same time.";
    };
  };

  config = {
    caos.datadog.enable = false;
    programs.nix-ld.enable = true;

    caos.secrets = lib.genAttrs [ "ticket" "token" "runtime-id" "cogora-token" ] (s: {
      secretId = "${cfg.secretPrefix}/${s}";
    });

    systemd.services.coglet-runner = {
      description = "cogorad runtime: Wasm coglets on Chaos";
      wantedBy = [ "multi-user.target" ];
      after = [
        "caos-secrets.service"
        "network-online.target"
      ];
      requires = [ "caos-secrets.service" ];
      wants = [ "network-online.target" ];
      path = [
        pkgs.awscli2
        pkgs.coreutils
      ];
      environment = {
        NIX_LD = config.environment.sessionVariables.NIX_LD;
        NIX_LD_LIBRARY_PATH = config.environment.sessionVariables.NIX_LD_LIBRARY_PATH;
        RUST_LOG = "info";
      };
      serviceConfig = {
        ExecStartPre = fetch;
        ExecStart = start;
        LoadCredential = [
          "ticket:${secret "ticket"}"
          "token:${secret "token"}"
          "runtime-id:${secret "runtime-id"}"
          "cogora-token:${secret "cogora-token"}"
        ];
        StateDirectory = "coglet-runner";
        DynamicUser = true;
        Restart = "always";
        RestartSec = 5;
        # Restart it before the kernel starts choosing victims.
        MemoryMax = "85%";
        LimitNOFILE = 65536;
        NoNewPrivileges = true;
        PrivateDevices = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        RestrictSUIDSGID = true;
        CapabilityBoundingSet = "";
      };
      # As caosd: a runtime that cannot start is retried forever.
      unitConfig.StartLimitIntervalSec = 0;
    };
  };
}
