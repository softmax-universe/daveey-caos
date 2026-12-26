#!/usr/bin/env bash
# Creates the EC2 machine of this fork's own server (configuration.nix).
# Where that is comes from the environment:
#
#   AWS_PROFILE ACCOUNT VPC SUBNET AZ   the account and the network to use
#   DLM_ROLE                            optional: the role that takes the snapshots
#
#   ./create.sh check                    read-only: identity, AMI, dry run
#   ./create.sh machine                  role, security group, instance, IP, daily snapshots
#   ./create.sh watch                    hourly snapshots too, and an alarm on the data disk
#   ./create.sh offsite <bucket>         the bucket for copies of the store (offsite.sh)
#   ./create.sh offsite-read <bucket> on for a restore the server may read them; then: off
#   ./create.sh pack-alarm               tells when packing (pack.sh) stops
#   ./create.sh deploy <rev>             start applying the caosd-fork role at <rev>
#   ./create.sh deploy-status            how far that is ("exited" and "success" when done)
#
# Every resource is made with Name=caosd-fork. The instance is found by that
# name or by daveey-caos, what it is called now. Its disks keep caosd-fork: the
# daily snapshots pick them by it.
set -euo pipefail
: "${AWS_PROFILE:?}" "${ACCOUNT:?}" "${VPC:?}" "${SUBNET:?}" "${AZ:?}"
export AWS_REGION="${AZ%?}" AWS_PAGER=""
NAME=caosd-fork
TYPE="${TYPE:-m7i.2xlarge}" ROOT_GB=100 DATA_GB="${DATA_GB:-400}"
DLM_ROLE="${DLM_ROLE:-AWSDataLifecycleManagerDefaultRole}"

q() { aws "$@" --output text; }
# `Project`: a policy in this account lets another machine run commands as root on
# every instance that has no such tag.
tags() { echo "ResourceType=$1,Tags=[{Key=Name,Value=$NAME},{Key=Project,Value=daveey-caos}]"; }
instance() {
  q ec2 describe-instances --filters "Name=tag:Name,Values=$NAME,daveey-caos" \
    Name=instance-state-name,Values=pending,running --query 'Reservations[].Instances[].InstanceId'
}
# Every volume named $NAME: hourly snapshots, 24 kept, and daily ones, seven kept.
snapshots() {
  cat <<JSON
{"ResourceTypes": ["VOLUME"], "TargetTags": [{"Key": "Name", "Value": "$NAME"}], "Schedules": [
  {"Name": "hourly", "CreateRule": {"Interval": 1, "IntervalUnit": "HOURS", "Times": ["00:30"]},
   "RetainRule": {"Count": 24}, "CopyTags": true},
  {"Name": "daily", "CreateRule": {"Interval": 24, "IntervalUnit": "HOURS", "Times": ["09:00"]},
   "RetainRule": {"Count": 7}, "CopyTags": true}]}
JSON
}
require_account() {
  local got; got=$(q sts get-caller-identity --query Account)
  if [ "$got" != "$ACCOUNT" ]; then echo "wrong account: $got" >&2; exit 1; fi
}
ami() {   # NixOS's own published images
  q ec2 describe-images --owners 427812963091 \
    --filters 'Name=name,Values=nixos/26.*' Name=architecture,Values=x86_64 \
    --query 'sort_by(Images,&CreationDate)[-1].ImageId'
}
on_host() {   # <seconds> <script>: run as root over SSM, print the output, fail if it fails
  local id cmd status; id=$(instance)
  cmd=$(aws ssm send-command --instance-ids "$id" --document-name AWS-RunShellScript \
    --parameters "$(jq -n --arg s "$2" --arg t "$1" '{commands:[$s],executionTimeout:[$t]}')" \
    --query Command.CommandId --output text)
  while :; do
    sleep 5
    status=$(q ssm get-command-invocation --command-id "$cmd" --instance-id "$id" --query Status 2>/dev/null || echo Pending)
    case "$status" in Pending | InProgress | Delayed) ;; *) break ;; esac
  done
  aws ssm get-command-invocation --command-id "$cmd" --instance-id "$id" \
    --query '[StandardOutputContent,StandardErrorContent]' --output text | tail -n 60
  if [ "$status" != Success ]; then echo "on the host: $status" >&2; return 1; fi
}

require_account
case "${1:-}" in
check)
  image=$(ami); echo "AMI $image"; echo "existing instance: $(instance)"
  aws ec2 run-instances --dry-run --image-id "$image" --instance-type "$TYPE" --subnet-id "$SUBNET" 2>&1 | tail -n 2 || true
  ;;
machine)
  if [ -n "$(instance)" ]; then echo "already there: $(instance)" >&2; exit 1; fi
  image=$(ami)
  # Shell over SSM and nothing else: no S3, no secrets, no other instance.
  aws iam create-role --role-name $NAME --tags Key=Name,Value=$NAME --assume-role-policy-document \
    '{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Principal":{"Service":"ec2.amazonaws.com"},"Action":"sts:AssumeRole"}]}' >/dev/null
  aws iam attach-role-policy --role-name $NAME --policy-arn arn:aws:iam::aws:policy/AmazonSSMManagedInstanceCore
  aws iam create-instance-profile --instance-profile-name $NAME >/dev/null
  aws iam add-role-to-instance-profile --instance-profile-name $NAME --role-name $NAME
  sleep 15
  sg=$(q ec2 create-security-group --group-name $NAME --description "Our own Chaos server" --vpc-id "$VPC" \
    --tag-specifications "$(tags security-group)" --query GroupId)
  # The same two openings as caosd-prod. Clients need the ticket.
  aws ec2 authorize-security-group-ingress --group-id "$sg" --ip-permissions \
    'IpProtocol=udp,FromPort=11204,ToPort=11204,IpRanges=[{CidrIp=0.0.0.0/0,Description=caos clients}]' \
    'IpProtocol=tcp,FromPort=80,ToPort=80,IpRanges=[{CidrIp=0.0.0.0/0,Description=iroh relay}]' >/dev/null
  id=$(q ec2 run-instances --image-id "$image" --instance-type "$TYPE" --subnet-id "$SUBNET" \
    --security-group-ids "$sg" --iam-instance-profile Name=$NAME --disable-api-termination \
    --metadata-options HttpTokens=required,HttpPutResponseHopLimit=1 \
    --block-device-mappings "[{\"DeviceName\":\"/dev/xvda\",\"Ebs\":{\"VolumeSize\":$ROOT_GB,\"VolumeType\":\"gp3\",\"Encrypted\":true}},{\"DeviceName\":\"/dev/sdf\",\"Ebs\":{\"VolumeSize\":$DATA_GB,\"VolumeType\":\"gp3\",\"Encrypted\":true,\"DeleteOnTermination\":false}}]" \
    --tag-specifications "$(tags instance)" "$(tags volume)" --query 'Instances[0].InstanceId')
  aws ec2 wait instance-running --instance-ids "$id"
  ip=$(q ec2 allocate-address --domain vpc --tag-specifications "$(tags elastic-ip)" --query AllocationId)
  aws ec2 associate-address --instance-id "$id" --allocation-id "$ip" >/dev/null
  aws dlm create-lifecycle-policy --description "$NAME daily" --state ENABLED \
    --execution-role-arn "arn:aws:iam::$ACCOUNT:role/$DLM_ROLE" --policy-details "$(snapshots)"
  echo "created $id"
  ;;
watch)
  policy=$(q dlm get-lifecycle-policies --query "Policies[?Description=='$NAME daily'].PolicyId")
  aws dlm update-lifecycle-policy --policy-id "$policy" --policy-details "$(snapshots)"
  # Whoever should hear the alarm is subscribed to this topic by hand.
  topic=$(q sns create-topic --name daveey-caos-alarms --query TopicArn)
  # Also when the server stops reporting.
  aws cloudwatch put-metric-alarm --alarm-name daveey-caos-data-disk \
    --alarm-description "The Chaos server's data disk is 70% full, or it has not said so for 15 minutes." \
    --namespace daveey-caos --metric-name DataDiskUsedPercent --statistic Maximum --period 300 \
    --evaluation-periods 3 --datapoints-to-alarm 3 --threshold 70 \
    --comparison-operator GreaterThanOrEqualToThreshold --treat-missing-data breaching \
    --alarm-actions "$topic" --ok-actions "$topic"
  ;;
offsite)
  bucket="${2:?offsite needs a new bucket name}"
  aws s3api create-bucket --bucket "$bucket" --create-bucket-configuration "LocationConstraint=$AWS_REGION" >/dev/null
  aws s3api put-public-access-block --bucket "$bucket" --public-access-block-configuration \
    BlockPublicAcls=true,IgnorePublicAcls=true,BlockPublicPolicy=true,RestrictPublicBuckets=true
  aws s3api put-bucket-encryption --bucket "$bucket" --server-side-encryption-configuration \
    '{"Rules": [{"ApplyServerSideEncryptionByDefault": {"SSEAlgorithm": "AES256"}}]}'
  aws s3api put-bucket-policy --bucket "$bucket" --policy "{\"Version\": \"2012-10-17\", \"Statement\": [
    {\"Sid\": \"OnlyTls\", \"Effect\": \"Deny\", \"Principal\": \"*\", \"Action\": \"s3:*\",
     \"Resource\": [\"arn:aws:s3:::$bucket\", \"arn:aws:s3:::$bucket/*\"], \"Condition\": {\"Bool\": {\"aws:SecureTransport\": \"false\"}}}]}"
  aws s3api put-bucket-tagging --bucket "$bucket" \
    --tagging "TagSet=[{Key=Name,Value=$NAME},{Key=Project,Value=daveey-caos}]"
  # What the server overwrites stays for as long as a copy does. It cannot delete.
  aws s3api put-bucket-versioning --bucket "$bucket" --versioning-configuration Status=Enabled
  aws s3api put-bucket-lifecycle-configuration --bucket "$bucket" --lifecycle-configuration '{"Rules": [
    {"ID": "two weeks", "Status": "Enabled", "Filter": {}, "Expiration": {"Days": 14},
     "NoncurrentVersionExpiration": {"NoncurrentDays": 14}, "AbortIncompleteMultipartUpload": {"DaysAfterInitiation": 1}}]}'
  aws iam put-role-policy --role-name $NAME --policy-name offsite --policy-document \
    "{\"Version\": \"2012-10-17\", \"Statement\": [{\"Effect\": \"Allow\", \"Action\": \"s3:PutObject\", \"Resource\": \"arn:aws:s3:::$bucket/store/*\"}]}"
  # No good look for five minutes.
  topic=$(q sns create-topic --name daveey-caos-alarms --query TopicArn)
  aws cloudwatch put-metric-alarm --alarm-name daveey-caos-offsite \
    --alarm-description "No copy of the Chaos server's store has reached S3 for five minutes." \
    --namespace daveey-caos --metric-name OffsiteCopyGood --statistic Sum --period 300 \
    --evaluation-periods 1 --threshold 1 --comparison-operator LessThanThreshold --treat-missing-data breaching \
    --alarm-actions "$topic" --ok-actions "$topic"
  echo "On the server, as root, before the next deploy:"
  echo "  (umask 077; nix shell nixpkgs#age -c age-keygen -o /data/caos/offsite.key 2>/dev/null)"
  echo "  echo OFFSITE_TARGET=s3://$bucket/store > /data/caos/offsite.env"
  echo "  echo OFFSITE_KEY=/data/caos/offsite.key >> /data/caos/offsite.env"
  ;;
offsite-read)
  bucket="${2:?offsite-read needs the bucket}"
  case "${3:-}" in
    on)
      aws iam put-role-policy --role-name $NAME --policy-name offsite-read --policy-document \
        "{\"Version\": \"2012-10-17\", \"Statement\": [
        {\"Effect\": \"Allow\", \"Action\": \"s3:GetObject\", \"Resource\": \"arn:aws:s3:::$bucket/store/*\"},
        {\"Effect\": \"Allow\", \"Action\": \"s3:ListBucket\", \"Resource\": \"arn:aws:s3:::$bucket\"}]}"
      ;;
    off) aws iam delete-role-policy --role-name $NAME --policy-name offsite-read ;;
    *) echo "offsite-read <bucket> on, or off" >&2; exit 2 ;;
  esac
  ;;
pack-alarm)
  # Once `pack-allowed` is there: until then no round ends well.
  topic=$(q sns create-topic --name daveey-caos-alarms --query TopicArn)
  aws cloudwatch put-metric-alarm --alarm-name daveey-caos-packing \
    --alarm-description "No packing round has ended well for three hours: see /data/caos/pack-stopped, pack-running and who holds /data/caos/stack/pack.lock." \
    --namespace daveey-caos --metric-name PackingGood --statistic Sum --period 3600 \
    --evaluation-periods 3 --threshold 1 --comparison-operator LessThanThreshold --treat-missing-data breaching \
    --alarm-actions "$topic" --ok-actions "$topic"
  ;;
deploy)
  rev="${2:?deploy needs the commit of the fork}"
  on_host 7200 "set -eu
export PATH=/run/wrappers/bin:/run/current-system/sw/bin HOME=/root NIX_CONFIG='experimental-features = nix-command flakes'
if [ ! -e /dev/disk/by-label/caos-data ]; then
  root=\$(lsblk -no PKNAME \"\$(findmnt -n -o SOURCE /)\")
  disks=\$(lsblk -dno NAME,TYPE | grep disk | cut -d' ' -f1 | grep -v \"^\$root\$\")
  [ \$(echo \"\$disks\" | wc -w) = 1 ] || { echo \"expected one data disk, found: \$disks\"; exit 1; }
  [ -z \"\$(blkid /dev/\$disks || true)\" ] || { echo 'the data disk is not empty'; exit 1; }
  mkfs.ext4 -q -L caos-data /dev/\$disks
  udevadm settle
fi
# Mounted before the switch, which otherwise makes /data/caos on the root disk
# and then hides it under this mount, and caosd finds no directory.
if ! mountpoint -q /data; then
  mkdir -p /data
  mount /dev/disk/by-label/caos-data /data
fi
# Its own unit: the switch may restart the agent that runs this command.
systemctl reset-failed caos-deploy 2>/dev/null || true
systemd-run --unit=caos-deploy --property=RemainAfterExit=yes --setenv=HOME=/root --setenv=PATH=\$PATH --setenv=NIX_CONFIG=\"\$NIX_CONFIG\" \\
  nix run 'github:softmax-universe/daveey-caos/$rev#deploy-caosd-fork'"
  ;;
deploy-status)
  on_host 120 "export PATH=/run/current-system/sw/bin
systemctl show caos-deploy -p ActiveState -p SubState -p Result
systemctl is-active caosd; journalctl -u caos-deploy -n 15 -o cat --no-pager; df -h / /data"
  ;;
*) echo "usage: $0 check|machine|watch|pack-alarm|deploy <rev>|deploy-status" >&2; exit 2 ;;
esac
