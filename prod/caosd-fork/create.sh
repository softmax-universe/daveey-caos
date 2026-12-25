#!/usr/bin/env bash
# Creates the EC2 machine of this fork's own server (configuration.nix) and
# copies an older server's data to it. Where that is comes from the environment:
#
#   AWS_PROFILE ACCOUNT VPC SUBNET AZ   the account and the network to use
#   DLM_ROLE                            optional: the role that takes the daily snapshots
#   OLD_INSTANCE                        for `copy`: the instance with the old data,
#                                       of which only a disk snapshot is taken
#
#   ./create.sh check                    read-only: identity, AMI, dry run
#   ./create.sh machine                  role, security group, instance, IP, daily snapshots
#   ./create.sh deploy <rev>             start applying the caosd-fork role at <rev>
#   ./create.sh deploy-status            how far that is ("exited" and "success" when done)
#   ./create.sh copy                     copy the data, then start on it
#   ./create.sh cleanup-copy             delete the temporary volume; delete its snapshot by hand once a daily one exists
#
# Every resource carries Name=caosd-fork. State is found by that tag.
set -euo pipefail
: "${AWS_PROFILE:?}" "${ACCOUNT:?}" "${VPC:?}" "${SUBNET:?}" "${AZ:?}"
export AWS_REGION="${AZ%?}" AWS_PAGER=""
NAME=caosd-fork
TYPE="${TYPE:-m7i.2xlarge}" ROOT_GB=100 DATA_GB="${DATA_GB:-300}"
DLM_ROLE="${DLM_ROLE:-AWSDataLifecycleManagerDefaultRole}"
OLD_DIR=var/lib/daveey-caos/stack

q() { aws "$@" --output text; }
tags() { echo "ResourceType=$1,Tags=[{Key=Name,Value=$NAME}]"; }
instance() {
  q ec2 describe-instances --filters "Name=tag:Name,Values=$NAME" \
    Name=instance-state-name,Values=pending,running --query 'Reservations[].Instances[].InstanceId'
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
  # Daily snapshots, seven kept.
  aws dlm create-lifecycle-policy --description "$NAME daily" --state ENABLED \
    --execution-role-arn "arn:aws:iam::$ACCOUNT:role/$DLM_ROLE" \
    --policy-details "{\"ResourceTypes\":[\"VOLUME\"],\"TargetTags\":[{\"Key\":\"Name\",\"Value\":\"$NAME\"}],\"Schedules\":[{\"Name\":\"daily\",\"CreateRule\":{\"Interval\":24,\"IntervalUnit\":\"HOURS\",\"Times\":[\"09:00\"]},\"RetainRule\":{\"Count\":7},\"CopyTags\":true}]}"
  echo "created $id"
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
copy)
  : "${OLD_INSTANCE:?}"
  id=$(instance)
  dev=$(q ec2 describe-instances --instance-ids "$OLD_INSTANCE" --query 'Reservations[0].Instances[0].RootDeviceName')
  old=$(q ec2 describe-instances --instance-ids "$OLD_INSTANCE" \
    --query "Reservations[0].Instances[0].BlockDeviceMappings[?DeviceName=='$dev'].Ebs.VolumeId")
  snap=$(q ec2 create-snapshot --volume-id "$old" --description "old fork Chaos server, before the copy to $NAME" \
    --tag-specifications "ResourceType=snapshot,Tags=[{Key=Name,Value=$NAME-old-server}]" --query SnapshotId)
  echo "snapshot $snap of $old"
  until aws ec2 wait snapshot-completed --snapshot-ids "$snap"; do sleep 5; done
  vol=$(q ec2 create-volume --snapshot-id "$snap" --availability-zone "$AZ" --volume-type gp3 --iops 6000 --throughput 500 \
    --tag-specifications "ResourceType=volume,Tags=[{Key=Name,Value=$NAME-old-server}]" --query VolumeId)
  aws ec2 wait volume-available --volume-ids "$vol"
  aws ec2 attach-volume --volume-id "$vol" --instance-id "$id" --device /dev/sdg >/dev/null
  aws ec2 wait volume-in-use --volume-ids "$vol"
  sleep 10
  # nvme serials name the volume, so the right disk is mounted. Once
  # read-write, so that ext4 replays the journal of a disk that was in use.
  # The new server's own identity (iroh) stays; the old one is not copied.
  on_host 14400 "set -eu
export PATH=/run/wrappers/bin:/run/current-system/sw/bin
disk=\$(lsblk -dno NAME,SERIAL | grep ${vol/-/} | cut -d' ' -f1)
part=\$(lsblk -bnro NAME,SIZE,FSTYPE /dev/\$disk | grep ext4 | sort -k2 -n | tail -n1 | cut -d' ' -f1)
mkdir -p /mnt/old; mount /dev/\$part /mnt/old; mount -o remount,ro /mnt/old
from=/mnt/old/$OLD_DIR; to=/data/caos/stack; test -d \$from/git
systemctl stop caosd
mkdir /data/caos/first-start
for d in git redis registry secrets.git grant-history; do
  if [ -e \$to/\$d ]; then mv \$to/\$d /data/caos/first-start/; fi
  cp -a \$from/\$d \$to/\$d
  find \$to/\$d -uid 1000 -exec chown -h caos:caos {} +
  a=\$(find \$from/\$d -type f | wc -l); b=\$(find \$to/\$d -type f | wc -l)
  echo \"\$d: \$a files there, \$b here\"; [ \$a = \$b ]
done
umount /mnt/old
systemctl start caosd
systemctl is-active caosd; df -h /data"
  ;;
cleanup-copy)
  vol=$(q ec2 describe-volumes --filters "Name=tag:Name,Values=$NAME-old-server" --query 'Volumes[].VolumeId')
  aws ec2 detach-volume --volume-id "$vol" >/dev/null; aws ec2 wait volume-available --volume-ids "$vol"
  aws ec2 delete-volume --volume-id "$vol"
  ;;
*) echo "usage: $0 check|machine|deploy <rev>|deploy-status|copy|cleanup-copy" >&2; exit 2 ;;
esac
