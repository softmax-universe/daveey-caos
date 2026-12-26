# Fetches the large worker images before a new machine takes its first job. Otherwise the
# first job of a kind waits for its image: 63 seconds for the 6 GB of `linux-swift`.
#
# Which ones: each machine tells in its tag `caos-images` the three large images that ran
# last on it, and a new one fetches those of all others. A machine without others in its
# group fetches none, so the jobs that made it start do not wait longer.
{
  config,
  pkgs,
  ...
}:
let
  tag = "caos-images";
  repository = "localhost:5000/caos";
  region = config.caos.secretsRegion;
  me = ''
    token=$(curl -sf -X PUT http://169.254.169.254/latest/api/token \
      -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')
    me=$(curl -sf -H "X-aws-ec2-metadata-token: $token" \
      http://169.254.169.254/latest/meta-data/instance-id)
  '';
in
{
  systemd.services.caos-image-fill = {
    description = "Fetch the large images that the other machines run";
    wantedBy = [ "multi-user.target" ];
    after = [
      "caos-secrets.service"
      "caos-server-address.service"
      "docker.service"
      "network-online.target"
    ];
    requires = [
      "caos-secrets.service"
      "docker.service"
    ];
    wants = [ "network-online.target" ];
    # Not required: without the images the first jobs are only slow.
    before = [
      "caos-runner.service"
      "caos-nix-runner.service"
    ];
    path = [
      config.systemd.package
      config.virtualisation.docker.package
      pkgs.awscli2
      pkgs.coreutils
      pkgs.curl
      pkgs.gnugrep
    ];
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
      # What is not here by then is fetched by the job that needs it.
      TimeoutStartSec = "3min";
    };
    script = ''
      set -euo pipefail
      # The runner container has the registry's port as soon as it runs.
      if systemctl is-active --quiet caos-runner.service; then exit 0; fi
      export AWS_DEFAULT_REGION=${region}
      ${me}
      group=$(aws autoscaling describe-auto-scaling-instances --instance-ids "$me" \
        --query 'AutoScalingInstances[0].AutoScalingGroupName' --output text)
      tags=$(aws ec2 describe-instances \
        --filters "Name=tag:aws:autoscaling:groupName,Values=$group" Name=instance-state-name,Values=running \
        --query 'Reservations[].Instances[].Tags[?Key==`${tag}`].Value[]' --output text)
      mapfile -t digests < <(tr -s '[:space:]' '\n' <<<"$tags" | grep -xE '[0-9a-f]{64}' | sort -u)
      if [ "''${#digests[@]}" -eq 0 ]; then exit 0; fi

      ${config.caos.runner.irohVhost}/bin/iroh-vhost pin \
        127.0.0.1:5000=/run/caos-secrets/runner-ticket-registry &
      gateway=$!
      # The runner container wants the port right after this.
      trap 'kill "$gateway" 2>/dev/null && wait "$gateway" || true' EXIT
      until curl -sf --max-time 5 -o /dev/null http://127.0.0.1:5000/v2/; do
        kill -0 "$gateway"
        sleep 1
      done
      pulls=()
      for digest in "''${digests[@]}"; do
        docker pull --quiet "${repository}@sha256:$digest" &
        pulls+=("$!")
      done
      # An image that is gone from the registry must not keep the others away.
      for pull in "''${pulls[@]}"; do wait "$pull" || true; done
    '';
  };

  systemd.timers.caos-image-tag = {
    wantedBy = [ "timers.target" ];
    timerConfig = {
      OnCalendar = "minutely";
      AccuracySec = "1s";
    };
  };
  systemd.services.caos-image-tag = {
    description = "Tell new machines which large images ran here last";
    path = [
      config.virtualisation.docker.package
      pkgs.awscli2
      pkgs.coreutils
      pkgs.curl
    ];
    serviceConfig = {
      Type = "oneshot";
      TimeoutStartSec = 50;
      RuntimeDirectory = "caos-image-tag";
      RuntimeDirectoryPreserve = true;
    };
    script = ''
      set -euo pipefail
      dir=/run/caos-image-tag
      images=$(docker ps --no-trunc --format '{{.Image}}' | sort -u)
      while read -r image; do
        case "$image" in ${repository}@sha256:*) ;; *) continue ;; esac
        size=$(docker image inspect --format '{{.Size}}' "$image") || continue
        if [ "$size" -ge 1000000000 ]; then touch "$dir/''${image##*:}"; fi
      done <<<"$images"
      # Three, because a tag holds 256 characters.
      last=$(cd "$dir" && ls -t | head -n 3 | sort | tr '\n' ' ')
      if [ -z "$last" ] || [ "$last" = "$(cat "$dir/.told" 2>/dev/null)" ]; then exit 0; fi
      ${me}
      aws ec2 create-tags --region ${region} --resources "$me" --tags "Key=${tag},Value=''${last% }"
      printf %s "$last" >"$dir/.told"
    '';
  };
}
