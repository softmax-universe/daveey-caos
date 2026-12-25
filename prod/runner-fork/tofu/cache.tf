# Fills the nix cache. A machine that lives only for that builds the systems of one
# revision, signs them, uploads them and removes itself (README.md, "A new revision").
#
# Production's CI does this. Here neither GitHub nor the server gets the signing key:
# what the key signs runs as root on every runner machine.

resource "aws_ssm_parameter" "cache_revision" {
  name        = "/daveey-caos/cache-revision"
  description = "The commit of softmax-universe/daveey-caos that the next cache machine builds."
  type        = "String"
  value       = "unset"
  lifecycle { ignore_changes = [value] }
}

resource "aws_ssm_parameter" "core_revisions" {
  name        = "/daveey-caos/core-revisions"
  description = "The commits, with spaces between, whose core a new runner machine has ready for nix jobs (../store-fill.nix)."
  type        = "String"
  value       = "unset"
  lifecycle { ignore_changes = [value] }
}

resource "aws_iam_role" "cache" {
  name               = "daveey-caos-cache"
  assume_role_policy = data.aws_iam_policy_document.ec2.json
}

resource "aws_iam_instance_profile" "cache" {
  name = "daveey-caos-cache"
  role = aws_iam_role.cache.name
}

resource "aws_iam_role_policy_attachment" "cache_shell" {
  role       = aws_iam_role.cache.name
  policy_arn = "arn:aws:iam::aws:policy/AmazonSSMManagedInstanceCore"
}

data "aws_iam_policy_document" "cache" {
  statement {
    actions   = ["ssm:GetParameter"]
    resources = [aws_ssm_parameter.cache_revision.arn, aws_ssm_parameter.core_revisions.arn]
  }
  # The first machine makes the key, so the secret half never leaves AWS.
  statement {
    actions = [
      "secretsmanager:DescribeSecret",
      "secretsmanager:GetSecretValue",
      "secretsmanager:PutSecretValue",
    ]
    resources = [aws_secretsmanager_secret.nix_cache_signing_key.arn]
  }
  statement {
    actions   = ["s3:GetObject", "s3:ListBucket", "s3:GetBucketLocation"]
    resources = [aws_s3_bucket.store.arn, "${aws_s3_bucket.store.arn}/*"]
  }
  # Not `cogorad/`, which is in the same bucket.
  statement {
    actions = ["s3:PutObject"]
    resources = [for path in ["nix-cache-info", "*.narinfo", "nar/*", "core/*", "cache-log/*"] :
    "${aws_s3_bucket.store.arn}/${path}"]
  }
}

resource "aws_iam_role_policy" "cache" {
  name   = "daveey-caos-cache"
  role   = aws_iam_role.cache.id
  policy = data.aws_iam_policy_document.cache.json
}

resource "aws_security_group" "cache" {
  name        = "daveey-caos-cache"
  description = "Nothing comes in; shell through SSM"
  vpc_id      = data.aws_subnet.server.vpc_id
  egress {
    from_port   = 0
    to_port     = 0
    protocol    = "-1"
    cidr_blocks = ["0.0.0.0/0"]
  }
}

locals {
  cache_boot = <<-EOT
    { config, modulesPath, pkgs, ... }:
    {
      imports = [ "$${modulesPath}/virtualisation/amazon-image.nix" ];
      networking.hostName = "daveey-caos-cache";
      services.amazon-ssm-agent.enable = true;
      nix.settings.experimental-features = [ "nix-command" "flakes" ];
      systemd.timers.caos-cache = {
        wantedBy = [ "timers.target" ];
        timerConfig.OnActiveSec = "30s";
      };
      systemd.services.caos-cache = {
        path = [ pkgs.git config.nix.package pkgs.awscli2 pkgs.jq ];
        environment.HOME = "/root";
        serviceConfig = {
          Type = "oneshot";
          Restart = "on-failure";
          RestartSec = "30s";
          RuntimeDirectory = "caos-cache";
          RuntimeDirectoryMode = "0700";
        };
        onSuccess = [ "caos-cache-end.service" ];
        script = ''
          set -euo pipefail
          cache='s3://${aws_s3_bucket.store.bucket}?region=${local.region}'
          secret=${aws_secretsmanager_secret.nix_cache_signing_key.name}
          key=$RUNTIME_DIRECTORY/key
          umask 077

          # Asked for this way, a failed call cannot look like a missing key and
          # replace the one that every machine trusts.
          versions=$(aws secretsmanager describe-secret --region ${local.region} --secret-id "$secret" \
            --query 'length(keys(VersionIdsToStages || `{}`))' --output text)
          if [ "$versions" = 0 ]; then
            nix key generate-secret --key-name daveey-caos-1 > "$key"
            aws secretsmanager put-secret-value --region ${local.region} --secret-id "$secret" \
              --secret-string "file://$key" > /dev/null
          else
            aws secretsmanager get-secret-value --region ${local.region} --secret-id "$secret" \
              --query SecretString --output text > "$key"
          fi
          public=$(nix key convert-secret-to-public < "$key")
          echo "public key: $public"

          rev=$(aws ssm get-parameter --region ${local.region} \
            --name ${aws_ssm_parameter.cache_revision.name} --query Parameter.Value --output text)
          systems=github:softmax-universe/daveey-caos/$rev#nixosConfigurations
          nix build --no-link --print-out-paths \
            --option extra-substituters "$cache" --option extra-trusted-public-keys "$public" \
            "$systems.runner-fork.config.system.build.toplevel" \
            "$systems.runner-fork-coglets.config.system.build.toplevel" \
            "$systems.coglet-runner-fork.config.system.build.toplevel" > "$RUNTIME_DIRECTORY/built"

          # With what was needed to build them, as in production, so that the next
          # revision builds only what changed.
          while read -r out; do
            echo "$out"
            drv=$(nix-store --query --deriver "$out")
            if [ -e "$drv" ]; then
              nix-store --query --requisites --include-outputs "$drv"
            fi
          done < "$RUNTIME_DIRECTORY/built" > "$RUNTIME_DIRECTORY/all"
          # And the sources that flake.lock names: GitHub makes a machine that asks for
          # them wait for minutes when it has had too many requests.
          sources() { nix flake archive --json "$1" | jq -r '.. | .path? // empty' | sort -u; }
          sources "github:softmax-universe/daveey-caos/$rev" >> "$RUNTIME_DIRECTORY/all"
          grep -v '\.drv$' "$RUNTIME_DIRECTORY/all" | sort -u > "$RUNTIME_DIRECTORY/paths"
          # Asked once for the sign-in: under load the machine does not answer each of
          # nix's own requests for it in time, and the upload breaks off.
          credentials=$(aws configure export-credentials --format env)
          eval "$credentials"
          nix copy --option http-connections 8 \
            --to "$cache&compression=zstd&parallel-compression=true&secret-key=$key" \
            --stdin < "$RUNTIME_DIRECTORY/paths"
          echo "in the cache for $rev:"
          cat "$RUNTIME_DIRECTORY/built"

          # What the nix jobs of a core build (../store-fill.nix): the results, and what
          # the workspace itself is built from, because the next commit changes only that.
          revisions=$(aws ssm get-parameter --region ${local.region} \
            --name ${aws_ssm_parameter.core_revisions.name} --query Parameter.Value --output text)
          if [ "$revisions" = unset ]; then revisions=; fi
          for core in $revisions; do
            packages=github:softmax-universe/daveey-caos/$core#packages.x86_64-linux
            nix build --no-link --print-out-paths \
              --option extra-substituters "$cache" --option extra-trusted-public-keys "$public" \
              "$packages.caos-core-parts" "$packages.caos-worker-cargo-docker" \
              "$packages.caos-worker-runner-docker" "$packages.caos-worker-flake-builder-docker" \
              > "$RUNTIME_DIRECTORY/core"
            sources "github:softmax-universe/daveey-caos/$core" >> "$RUNTIME_DIRECTORY/core"
            workspace=$(nix path-info --derivation "$packages.worker-cargo")
            nix-store --query --references "$workspace" > "$RUNTIME_DIRECTORY/inputs"
            grep -v '\.drv$' "$RUNTIME_DIRECTORY/inputs" >> "$RUNTIME_DIRECTORY/core"
            # Made and not only asked for: the workspace itself came from the cache, so
            # what it is built from need not be here.
            grep '\.drv$' "$RUNTIME_DIRECTORY/inputs" | xargs nix-store --realise \
              --option extra-substituters "$cache" --option extra-trusted-public-keys "$public" \
              > "$RUNTIME_DIRECTORY/outputs"
            grep -vE -- '-(debug|doc|info|man)$' "$RUNTIME_DIRECTORY/outputs" >> "$RUNTIME_DIRECTORY/core"
            nix copy --option http-connections 8 \
              --to "$cache&compression=zstd&parallel-compression=true&secret-key=$key" \
              --stdin < "$RUNTIME_DIRECTORY/core"
            aws s3 cp --region ${local.region} --only-show-errors "$RUNTIME_DIRECTORY/core" \
              "s3://${aws_s3_bucket.store.bucket}/core/$core"
            echo "the core of $core is in the cache: $(wc -l < "$RUNTIME_DIRECTORY/core") paths"
          done
        '';
      };
      # Done, or not done in two hours.
      systemd.timers.caos-cache-end = {
        wantedBy = [ "timers.target" ];
        timerConfig.OnActiveSec = "2h";
      };
      systemd.services.caos-cache-end = {
        path = [ pkgs.awscli2 ];
        script = ''
          journalctl --unit caos-cache --output short-iso | aws s3 cp --region ${local.region} \
            - "s3://${aws_s3_bucket.store.bucket}/cache-log/$(date -u +%Y-%m-%dT%H-%M-%S).log" || true
          systemctl poweroff
        '';
      };
      system.stateVersion = "25.11";
    }
  EOT
}

resource "aws_launch_template" "cache" {
  name                                 = "daveey-caos-cache"
  image_id                             = data.aws_ami.nixos.id
  instance_type                        = var.runner_instance_type
  user_data                            = base64encode(local.cache_boot)
  update_default_version               = true
  instance_initiated_shutdown_behavior = "terminate"

  iam_instance_profile {
    arn = aws_iam_instance_profile.cache.arn
  }

  network_interfaces {
    associate_public_ip_address = true
    subnet_id                   = data.aws_subnet.server.id
    security_groups             = [aws_security_group.cache.id]
  }

  block_device_mappings {
    device_name = data.aws_ami.nixos.root_device_name
    ebs {
      volume_size           = 100
      volume_type           = "gp3"
      encrypted             = true
      delete_on_termination = true
    }
  }

  metadata_options {
    http_tokens                 = "required"
    http_put_response_hop_limit = 1
  }

  # `Project` keeps others out, as in main.tf.
  dynamic "tag_specifications" {
    for_each = ["instance", "volume"]
    content {
      resource_type = tag_specifications.value
      tags          = { Name = "daveey-caos-cache", Project = "daveey-caos" }
    }
  }
}
