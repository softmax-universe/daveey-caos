# The runner machines of the fork's own server, daveey-caos: an auto-scaling group of
# container runners and one of Wasm coglet runners. The server itself is made
# by prod/caosd-fork/create.sh and only looked up here. README.md says how to use this.
#
# Modelled on production's, metta devops/tf/caos/runner.tf.

terraform {
  required_version = ">= 1.8"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.0"
    }
  }
  # Bucket and region come from the command line (README.md).
  backend "s3" {
    key          = "daveey-caos/runners.tfstate"
    use_lockfile = true
  }
}

provider "aws" {
  region              = "us-west-2"
  allowed_account_ids = ["767406518141"]
  default_tags {
    tags = { Project = "daveey-caos" }
  }
}

variable "server_instance_id" {
  description = "The server. The runners go into its subnet."
  type        = string
  default     = "i-093ff6b882c6588f6"
}

variable "server_role" {
  description = "Its instance role, which reports the queue and writes the tickets."
  type        = string
  default     = "caosd-fork"
}

variable "runner_min" {
  description = "Container runners that are always there."
  type        = number
  default     = 0
}

variable "runner_max" {
  description = "The most container runners at once. This bounds the cost."
  type        = number
  default     = 3
}

variable "runner_coglets" {
  description = "Whether the container runners run coglets too. They then take no nix jobs, and one is always there (README.md)."
  type        = bool
  default     = false
}

variable "runner_instance_type" {
  description = "8 slots each (prod/runner/configuration.nix), as in production."
  type        = string
  default     = "m7i.4xlarge"
}

variable "coglet_runner_max" {
  description = "0 for none. Otherwise there are always two, and up to this many. Fewer than runtimes (prod/coglet-runner)."
  type        = number
  default     = 0
  validation {
    condition     = contains([0, 1, 2, 3, 4], var.coglet_runner_max)
    error_message = "At most 4 coglet runners."
  }
}

variable "coglet_runner_instance_type" {
  description = "Not a burstable type: a step that gets no CPU for 2 s faults its coglet."
  type        = string
  default     = "m7i.large"
}

data "aws_region" "current" {}
data "aws_caller_identity" "current" {}
data "aws_instance" "server" { instance_id = var.server_instance_id }
data "aws_subnet" "server" { id = data.aws_instance.server.subnet_id }

data "aws_ami" "nixos" {
  owners      = ["427812963091"] # NixOS's own
  most_recent = true
  filter {
    name   = "name"
    values = ["nixos/26.*"]
  }
  filter {
    name   = "architecture"
    values = ["x86_64"]
  }
}

locals {
  region  = data.aws_region.current.region
  account = data.aws_caller_identity.current.account_id
}

# --- what the machines read -------------------------------------------------------

# The nix cache, and the cogorad binaries below `cogorad/`.
resource "aws_s3_bucket" "store" {
  bucket = "daveey-caos-${local.account}"
}

resource "aws_s3_bucket_public_access_block" "store" {
  bucket                  = aws_s3_bucket.store.id
  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

# Created empty. The values are written by hand once and never enter the state.
resource "aws_secretsmanager_secret" "runner_ticket" {
  for_each = {
    server   = "Iroh ticket to daveey-caos's server. Container runners only."
    registry = "Iroh ticket to daveey-caos's registry. Container runners only."
    redis    = "Iroh ticket to daveey-caos's redis. Container runners only."
    token    = "What daveey-caos's server asks its runners for (CAOS_RUNNER_TOKEN)."
  }
  name        = "daveey-caos/runner-ticket/${each.key}"
  description = each.value
}

resource "aws_secretsmanager_secret" "coglet_runner" {
  for_each = {
    ticket       = "Iroh ticket (caos://...) to daveey-caos's server."
    token        = "What daveey-caos's server asks its runners for (CAOS_RUNNER_TOKEN)."
    runtime-ids  = "A line '<name> <secret id>' for each runtime. Who has an id can read and change its coglets."
    cogora-login = "Lines COGORA_TOKEN=, CF_ACCESS_CLIENT_ID= and CF_ACCESS_CLIENT_SECRET= of the runtimes."
  }
  name        = "daveey-caos/coglet-runner/${each.key}"
  description = each.value
}

# Cogora's way to the server: the client ticket.
resource "aws_secretsmanager_secret" "cogora_ticket" {
  name        = "daveey-caos/cogora-hub/ticket"
  description = "Client ticket (caos://...) to daveey-caos's server. cogora-hub only."
}

# Athena's, for its worker on the machine `caos-runner`. Each machine of Athena has the
# role, so the secret itself says who may read it, and only while Athena fetches it.
resource "aws_secretsmanager_secret" "athena_ticket" {
  name        = "daveey-caos/athena/ticket"
  description = "Client ticket (caos://...) to daveey-caos's server. Athena's caos-runner only."
}

variable "athena_reads_ticket" {
  description = "The instance that may read Athena's ticket now, i-..., or nothing."
  type        = string
  default     = ""
}

resource "aws_secretsmanager_secret_policy" "athena_ticket" {
  count      = var.athena_reads_ticket == "" ? 0 : 1
  secret_arn = aws_secretsmanager_secret.athena_ticket.arn
  policy     = data.aws_iam_policy_document.athena_ticket.json
}

data "aws_iam_policy_document" "athena_ticket" {
  statement {
    actions   = ["secretsmanager:GetSecretValue"]
    resources = ["*"]
    principals {
      type        = "AWS"
      identifiers = ["arn:aws:iam::${local.account}:role/athena-prod-worker"]
    }
    condition {
      test     = "StringLike"
      variable = "aws:userid"
      values   = ["*:${var.athena_reads_ticket}"]
    }
  }
}

resource "aws_secretsmanager_secret" "nix_cache_signing_key" {
  name        = "daveey-caos/nix-cache-signing-key"
  description = "Signs what is put into the nix cache. The public half is in prod/runner-fork/cache.nix."
}

# The revisions that a new machine boots. A runner of another revision than the server
# may not speak its protocol.
resource "aws_ssm_parameter" "deployed_revision" {
  name        = "/daveey-caos/deployed-revision"
  description = "The commit of softmax-universe/daveey-caos that the server and its runners run."
  type        = "String"
  value       = "unset"
  lifecycle { ignore_changes = [value] }
}

resource "aws_ssm_parameter" "cogorad_release" {
  name        = "/daveey-caos/cogorad-release"
  description = "'<cogora commit> <sha256 of the binary>' that the coglet runners run."
  type        = "String"
  value       = "unset"
  lifecycle { ignore_changes = [value] }
}

# --- roles ------------------------------------------------------------------------

data "aws_iam_policy_document" "ec2" {
  statement {
    actions = ["sts:AssumeRole"]
    principals {
      type        = "Service"
      identifiers = ["ec2.amazonaws.com"]
    }
  }
}

locals {
  kinds = {
    runner = {
      secrets = concat(
        [for s in aws_secretsmanager_secret.runner_ticket : s.arn],
        var.runner_coglets ? [for s in aws_secretsmanager_secret.coglet_runner : s.arn] : [],
      )
      parameters = concat(
        [aws_ssm_parameter.deployed_revision.arn, aws_ssm_parameter.core_revisions.arn],
        var.runner_coglets ? [aws_ssm_parameter.cogorad_release.arn] : [],
      )
      tags = concat(["caos-leaving", "caos-images"], var.runner_coglets ? ["caos-coglets"] : [])
    }
    coglet-runner = {
      secrets    = [for s in aws_secretsmanager_secret.coglet_runner : s.arn]
      parameters = [aws_ssm_parameter.deployed_revision.arn, aws_ssm_parameter.cogorad_release.arn]
      tags       = ["caos-coglets"]
    }
  }
}

resource "aws_iam_role" "machine" {
  for_each           = local.kinds
  name               = "daveey-caos-${each.key}"
  assume_role_policy = data.aws_iam_policy_document.ec2.json
}

resource "aws_iam_instance_profile" "machine" {
  for_each = local.kinds
  name     = "daveey-caos-${each.key}"
  role     = aws_iam_role.machine[each.key].name
}

resource "aws_iam_role_policy_attachment" "shell" {
  for_each   = local.kinds
  role       = aws_iam_role.machine[each.key].name
  policy_arn = "arn:aws:iam::aws:policy/AmazonSSMManagedInstanceCore"
}

data "aws_iam_policy_document" "machine" {
  for_each = local.kinds
  statement {
    actions   = ["secretsmanager:GetSecretValue"]
    resources = each.value.secrets
  }
  statement {
    actions   = ["ssm:GetParameter"]
    resources = each.value.parameters
  }
  statement {
    actions   = ["s3:GetObject", "s3:ListBucket", "s3:GetBucketLocation"]
    resources = [aws_s3_bucket.store.arn, "${aws_s3_bucket.store.arn}/*"]
  }
  # A namespace of its own: the numbers in `daveey-caos` start container runners.
  dynamic "statement" {
    for_each = contains(each.value.tags, "caos-coglets") ? [1] : []
    content {
      actions   = ["cloudwatch:PutMetricData"]
      resources = ["*"]
      condition {
        test     = "StringEquals"
        variable = "cloudwatch:namespace"
        values   = ["daveey-caos/coglets"]
      }
    }
  }
  # A machine that is not needed, or never became a runner, removes itself.
  statement {
    actions   = ["autoscaling:DescribeAutoScalingInstances", "autoscaling:DescribeAutoScalingGroups"]
    resources = ["*"]
  }
  statement {
    actions   = ["autoscaling:TerminateInstanceInAutoScalingGroup"]
    resources = ["arn:aws:autoscaling:${local.region}:${local.account}:autoScalingGroup:*:autoScalingGroupName/daveey-caos-${each.key}"]
  }
  # The machines of a group see each other, and mark themselves: a container runner that
  # is about to leave (prod/runner-fork), a coglet runner that is ready (prod/coglet-runner).
  statement {
    actions   = ["ec2:DescribeInstances"]
    resources = ["*"]
  }
  statement {
    actions   = ["ec2:CreateTags", "ec2:DeleteTags"]
    resources = ["arn:aws:ec2:${local.region}:${local.account}:instance/*"]
    condition {
      test     = "StringEquals"
      variable = "aws:ResourceTag/aws:autoscaling:groupName"
      values   = ["daveey-caos-${each.key}"]
    }
    condition {
      test     = "ForAllValues:StringEquals"
      variable = "aws:TagKeys"
      values   = each.value.tags
    }
    # A request to delete tags that names none would delete them all.
    condition {
      test     = "Null"
      variable = "aws:TagKeys"
      values   = ["false"]
    }
  }
}

resource "aws_iam_role_policy" "machine" {
  for_each = local.kinds
  name     = "daveey-caos-${each.key}"
  role     = aws_iam_role.machine[each.key].id
  policy   = data.aws_iam_policy_document.machine[each.key].json
}

# As in production, the server writes tickets but has no access to the cache: it runs
# other people's jobs, and what is in the cache runs as root on every machine.
data "aws_iam_policy_document" "server" {
  statement {
    actions   = ["cloudwatch:PutMetricData"]
    resources = ["*"]
    condition {
      test     = "StringEquals"
      variable = "cloudwatch:namespace"
      values   = ["daveey-caos"]
    }
  }
  statement {
    actions = ["secretsmanager:PutSecretValue"]
    resources = concat(
      [for s in aws_secretsmanager_secret.runner_ticket : s.arn],
      [for k in ["ticket", "token"] : aws_secretsmanager_secret.coglet_runner[k].arn],
      [aws_secretsmanager_secret.cogora_ticket.arn, aws_secretsmanager_secret.athena_ticket.arn],
    )
  }
}

resource "aws_iam_role_policy" "server" {
  name   = "daveey-caos-runners"
  role   = var.server_role
  policy = data.aws_iam_policy_document.server.json
}

# cogora-hub is not made here: its role only gets to read its own ticket.
data "aws_instance" "cogora_hub" {
  filter {
    name   = "tag:Name"
    values = ["cogora-hub"]
  }
  filter {
    name   = "instance-state-name"
    values = ["running", "stopped"]
  }
}

data "aws_iam_instance_profile" "cogora_hub" {
  name = data.aws_instance.cogora_hub.iam_instance_profile
}

data "aws_iam_policy_document" "cogora_hub" {
  statement {
    actions   = ["secretsmanager:GetSecretValue"]
    resources = [aws_secretsmanager_secret.cogora_ticket.arn]
  }
}

resource "aws_iam_role_policy" "cogora_hub" {
  name   = "daveey-caos-ticket"
  role   = data.aws_iam_instance_profile.cogora_hub.role_name
  policy = data.aws_iam_policy_document.cogora_hub.json
}

# --- machines ---------------------------------------------------------------------

# One group per kind, so that access to the server can be given to one of them alone.
resource "aws_security_group" "machine" {
  for_each    = local.kinds
  name        = "daveey-caos-${each.key}"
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
  # Made once at setup (README.md). Without it a machine builds its system itself.
  cache_key = fileexists("${path.module}/../nix-cache.pub") ? trimspace(file("${path.module}/../nix-cache.pub")) : ""

  # First boot from a bare NixOS image: 30 s later a timer switches the machine to its
  # role. A timer and not a unit, because `nixos-rebuild switch` inside the switch that
  # waits for it would deadlock. The role has none of this, so it runs once.
  #
  # Production's has no `caos-give-up`. With it a container runner that cannot join is not
  # paid for longer than an hour; while jobs wait, the alarm asks for another. A
  # coglet runner is replaced instead, because its group must have one.
  boot = { for kind, role in { runner = var.runner_coglets ? "runner-fork-coglets" : "runner-fork", coglet-runner = "coglet-runner-fork" } : kind => <<-EOT
    { config, modulesPath, pkgs, ... }:
    {
      imports = [ "$${modulesPath}/virtualisation/amazon-image.nix" ];
      networking.hostName = "${role}";
      services.amazon-ssm-agent.enable = true;
      nix.settings.experimental-features = [ "nix-command" "flakes" ];
      environment.systemPackages = [ pkgs.git ];
      systemd.timers.caos-join = {
        wantedBy = [ "timers.target" ];
        timerConfig.OnActiveSec = "30s";
      };
      systemd.services.caos-join = {
        path = [ config.system.build.nixos-rebuild pkgs.git config.nix.package pkgs.awscli2 ];
        serviceConfig = {
          Type = "oneshot";
          Restart = "on-failure";
          RestartSec = "30s";
        };
        script = ''
          rev=$(aws ssm get-parameter --region ${local.region} \
            --name ${aws_ssm_parameter.deployed_revision.name} --query Parameter.Value --output text)
          # Asked once for the sign-in: under load the machine does not answer each of nix's
          # own requests for it in time, and then what is in the cache is built again.
          credentials=$(aws configure export-credentials --format env)
          eval "$credentials"
          nixos-rebuild switch --refresh --flake "github:softmax-universe/daveey-caos/$rev#${role}" \
            --option extra-substituters 's3://${aws_s3_bucket.store.bucket}?region=${local.region}' \
            --option extra-trusted-public-keys "${local.cache_key}"
        '';
      };
      systemd.timers.caos-give-up = {
        wantedBy = [ "timers.target" ];
        timerConfig.OnActiveSec = "1h";
      };
      systemd.services.caos-give-up = {
        path = [ pkgs.awscli2 pkgs.curl ];
        script = ''
          token=$(curl -sf -X PUT http://169.254.169.254/latest/api/token \
            -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')
          me=$(curl -sf -H "X-aws-ec2-metadata-token: $token" \
            http://169.254.169.254/latest/meta-data/instance-id)
          aws autoscaling terminate-instance-in-auto-scaling-group --region ${local.region} \
            --instance-id "$me" ${kind == "runner" ? "--should-decrement-desired-capacity" : "--no-should-decrement-desired-capacity"}
        '';
      };
      system.stateVersion = "25.11";
    }
  EOT
  }
  # Builds, image pulls and jobs share the disk. With gp3's 125 MB/s and 3000 writes a
  # second, one build made the start of a container take a minute.
  size = {
    runner        = { type = var.runner_instance_type, disk = 200, throughput = 500, iops = 6000 }
    coglet-runner = { type = var.coglet_runner_instance_type, disk = 30, throughput = 125, iops = 3000 }
  }
}

resource "aws_launch_template" "machine" {
  for_each               = local.kinds
  name                   = "daveey-caos-${each.key}"
  image_id               = data.aws_ami.nixos.id
  instance_type          = local.size[each.key].type
  user_data              = base64encode(local.boot[each.key])
  update_default_version = true

  iam_instance_profile {
    arn = aws_iam_instance_profile.machine[each.key].arn
  }

  # A public address for going out only: the VPC has no NAT gateway.
  network_interfaces {
    associate_public_ip_address = true
    security_groups             = [aws_security_group.machine[each.key].id]
  }

  block_device_mappings {
    device_name = data.aws_ami.nixos.root_device_name
    ebs {
      volume_size           = local.size[each.key].disk
      volume_type           = "gp3"
      throughput            = local.size[each.key].throughput
      iops                  = local.size[each.key].iops
      encrypted             = true
      delete_on_termination = true
    }
  }

  # /dev/kvm for the workers that ask for it, as in production.
  dynamic "cpu_options" {
    for_each = each.key == "runner" ? [1] : []
    content {
      nested_virtualization = "enabled"
    }
  }

  # The CPU of each minute for the alarms below; without it EC2 reports every five.
  dynamic "monitoring" {
    for_each = each.key == "runner" ? [1] : []
    content {
      enabled = true
    }
  }

  # Containers are one hop further away, so they cannot use the machine's role.
  metadata_options {
    http_tokens                 = "required"
    http_put_response_hop_limit = 1
  }

  # `Project` keeps others out: a role in this account may run commands on each machine
  # that has no such tag.
  dynamic "tag_specifications" {
    for_each = ["instance", "volume"]
    content {
      resource_type = tag_specifications.value
      tags          = { Name = "daveey-caos-${each.key}", Project = "daveey-caos" }
    }
  }
}

resource "aws_autoscaling_group" "runner" {
  name                = "daveey-caos-runner"
  min_size            = var.runner_coglets ? min(max(1, var.runner_min), var.runner_max) : var.runner_min
  max_size            = var.runner_max
  vpc_zone_identifier = [data.aws_subnet.server.id]

  # Only the machine itself knows whether it has a job (prod/runner-fork).
  protect_from_scale_in = true
  suspended_processes   = ["AZRebalance"]

  # About how long a machine takes until it runs jobs.
  default_instance_warmup = 360

  enabled_metrics = ["GroupInServiceInstances", "GroupDesiredCapacity"]

  launch_template {
    id      = aws_launch_template.machine["runner"].id
    version = "$Latest"
  }

  # The alarm and the machines change it.
  lifecycle { ignore_changes = [desired_capacity] }
}

resource "aws_autoscaling_policy" "more" {
  name                   = "waiting-jobs"
  autoscaling_group_name = aws_autoscaling_group.runner.name
  policy_type            = "StepScaling"
  adjustment_type        = "ChangeInCapacity"

  # One machine has 8 slots.
  step_adjustment {
    metric_interval_lower_bound = 0
    metric_interval_upper_bound = 8
    scaling_adjustment          = 1
  }
  step_adjustment {
    metric_interval_lower_bound = 8
    scaling_adjustment          = 2
  }
}

resource "aws_cloudwatch_metric_alarm" "waiting" {
  alarm_name          = "daveey-caos-waiting-jobs"
  alarm_description   = "Container jobs have waited for a slot for two minutes."
  namespace           = "daveey-caos"
  metric_name         = "WaitingJobs"
  statistic           = "Maximum"
  period              = 60
  evaluation_periods  = 2
  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 1
  treat_missing_data  = "notBreaching"
  alarm_actions       = [aws_autoscaling_policy.more.arn]
}

# The server gives a waiting job about ten minutes, and a new machine needs four of them.
# A machine that is already on its way counts, so the two alarms don't add one each.
resource "aws_cloudwatch_metric_alarm" "waiting_without_machine" {
  alarm_name          = "daveey-caos-waiting-without-machine"
  alarm_description   = "Container jobs wait and no machine is there."
  namespace           = "daveey-caos"
  metric_name         = "WaitingWithoutMachine"
  statistic           = "Maximum"
  period              = 60
  evaluation_periods  = 1
  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 1
  treat_missing_data  = "notBreaching"
  alarm_actions       = [aws_autoscaling_policy.more.arn]
}

# Heavy jobs fill the processor while slots are still free: then nothing waits, and the
# alarms above stay quiet while every job gets slower.
resource "aws_autoscaling_policy" "one_more" {
  name                   = "cpu"
  autoscaling_group_name = aws_autoscaling_group.runner.name
  policy_type            = "StepScaling"
  adjustment_type        = "ChangeInCapacity"
  step_adjustment {
    metric_interval_lower_bound = 0
    scaling_adjustment          = 1
  }
}

resource "aws_cloudwatch_metric_alarm" "cpu" {
  alarm_name        = "daveey-caos-runner-cpu"
  alarm_description = "The container runners' processors are full."
  namespace         = "AWS/EC2"
  metric_name       = "CPUUtilization"
  dimensions        = { AutoScalingGroupName = aws_autoscaling_group.runner.name }
  statistic         = "Average"
  # Early, because a new machine takes four minutes. Each minute has a value only with
  # `monitoring` in the launch template.
  period              = 60
  evaluation_periods  = 2
  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 65
  treat_missing_data  = "notBreaching"
  alarm_actions       = [aws_autoscaling_policy.one_more.arn]
}

# One machine can be full while the average says there is room: the server does not look
# at the load when it hands out a job. One more machine then takes some of the next jobs.
# Only one, because the busy machine stays busy, and each further one would help less.
resource "aws_cloudwatch_metric_alarm" "busiest" {
  alarm_name          = "daveey-caos-runner-busiest"
  alarm_description   = "One container runner's processors are full, and the group has no extra machine."
  evaluation_periods  = 3
  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 1
  treat_missing_data  = "notBreaching"
  alarm_actions       = [aws_autoscaling_policy.one_more.arn]

  metric_query {
    id          = "full"
    expression  = "IF(busiest >= 85 AND machines <= ${var.runner_min}, 1, 0)"
    label       = "A full machine, and no extra one"
    return_data = true
  }
  metric_query {
    id = "busiest"
    metric {
      namespace   = "AWS/EC2"
      metric_name = "CPUUtilization"
      dimensions  = { AutoScalingGroupName = aws_autoscaling_group.runner.name }
      stat        = "Maximum"
      period      = 60
    }
  }
  # What the group wants: a machine that is on its way counts.
  metric_query {
    id = "machines"
    metric {
      namespace   = "AWS/AutoScaling"
      metric_name = "GroupDesiredCapacity"
      dimensions  = { AutoScalingGroupName = aws_autoscaling_group.runner.name }
      stat        = "Maximum"
      period      = 60
    }
  }
}

# The machines share a fixed set of runtimes out among them (prod/coglet-runner), so one
# more takes runtimes over from the others, and a new one in place of a dead one finds
# their coglets in Chaos.
resource "aws_autoscaling_group" "coglet_runner" {
  name                = "daveey-caos-coglet-runner"
  min_size            = min(2, var.coglet_runner_max)
  max_size            = var.coglet_runner_max
  vpc_zone_identifier = [data.aws_subnet.server.id]

  # The last one that joined leaves first: that moves the fewest runtimes.
  termination_policies = ["NewestInstance"]
  suspended_processes  = ["AZRebalance"]

  # Setting itself up keeps a new machine busy, which says nothing about the coglets.
  default_instance_warmup = 900

  enabled_metrics = ["GroupInServiceInstances", "GroupDesiredCapacity"]

  launch_template {
    id      = aws_launch_template.machine["coglet-runner"].id
    version = "$Latest"
  }

  # The policy below changes it.
  lifecycle { ignore_changes = [desired_capacity] }
}

# Low, because a coglet whose step takes longer than 2 s is faulted: a full machine
# breaks coglets and does not only slow them.
resource "aws_autoscaling_policy" "coglet_cpu" {
  name                   = "cpu"
  autoscaling_group_name = aws_autoscaling_group.coglet_runner.name
  policy_type            = "TargetTrackingScaling"
  target_tracking_configuration {
    target_value = 50
    predefined_metric_specification {
      predefined_metric_type = "ASGAverageCPUUtilization"
    }
  }
}

# A machine restarts a runtime when its coglets use 85% of the memory. The fullest
# machine counts, not the average: runtimes differ in size and do not move by it. The
# group shrinks only when both policies agree.
resource "aws_autoscaling_policy" "coglet_memory" {
  name                   = "memory"
  autoscaling_group_name = aws_autoscaling_group.coglet_runner.name
  policy_type            = "TargetTrackingScaling"
  target_tracking_configuration {
    target_value = 70
    customized_metric_specification {
      namespace   = "daveey-caos/coglets"
      metric_name = "MemoryUsedPercent"
      statistic   = "Maximum"
      metric_dimension {
        name  = "AutoScalingGroupName"
        value = aws_autoscaling_group.coglet_runner.name
      }
    }
  }
}

# The files of a coglet take many times their size as memory while it is loaded, so this
# says sooner than the memory that a machine has too many. It only warns: which coglets
# live where is decided in Cogora.
resource "aws_cloudwatch_metric_alarm" "coglet_files" {
  alarm_name          = "daveey-caos-coglet-files"
  alarm_description   = "The coglets of one machine have 80 MiB of files or more."
  namespace           = "daveey-caos/coglets"
  metric_name         = "CogletFiles"
  dimensions          = { AutoScalingGroupName = aws_autoscaling_group.coglet_runner.name }
  statistic           = "Maximum"
  period              = 300
  evaluation_periods  = 1
  comparison_operator = "GreaterThanOrEqualToThreshold"
  threshold           = 80
  treat_missing_data  = "ignore"
}
