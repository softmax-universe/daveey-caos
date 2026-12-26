# daveey-caos: the server of this fork

One machine, set up with `create.sh` (its header says how) and configured in
`configuration.nix`. All state is on the data disk, label `caos-data`, mounted at
`/data`. It is snapshotted every hour (24 kept) and every day (7 kept).

## Restore the data disk from a snapshot

Tested on 2026-12-25 on another machine with a real hourly snapshot: 80 seconds
from asking for the volume to the first good answer, `git fsck` clean, every
object of the current tree of 11 coglets intact. That covers steps 1 to 5 and a
server started on the copy. Steps 6 to 9 have not been done on this server yet.

What it does not bring back: anything written after the snapshot, up to about an hour
and a quarter. For the git store, where everything but the registry is, step 5 closes
that gap to less than a minute, with the copies `offsite.sh` keeps in S3.

1. Take the newest snapshot of the data disk whose state is `completed`.
2. Make a volume of it in the zone of the machine, and wait until it is
   `available`:

   ```
   aws ec2 create-volume --snapshot-id <snapshot> --availability-zone <zone> \
     --volume-type gp3 --encrypted
   ```

3. Attach it. It is `/dev/disk/by-id/nvme-Amazon_Elastic_Block_Store_<volume id
   without the dash>`; do not go by the label, the old disk has the same one.
   **Before anything else, give it another label: `e2label <device> restored`.** The
   machine finds `/data` by the label, so with two of them a reboot can start the
   services on the copy, with the keys of the real server. That has happened on a test
   machine. Mount it somewhere else than `/data`, and see in `findmnt` that it is the
   copy.
4. Before anything starts on it: move every folder whose name begins with `iroh`, in
   `caos/` and in `caos/stack/` of the copy, aside. They hold the keys of the tickets
   as of the snapshot, revoked ones too. The start makes new keys. Two listeners with
   one key must never be online together.

   For a test on another machine, delete them in the copy, and `caos/runner-token.env`
   too, and mask `caosd` and `caos-offsite` there (`systemctl mask`, which lasts over a
   boot) before the disk is attached. Take `caos/offsite.key` out of the copy when step 5
   is done. Detach the copy before the machine reboots.
5. Bring the store in the copy up to the last copy in S3, with the target from
   `caos/offsite.env`. It ends with `git fsck` and "complete"; a badly formed tree that it
   names was stored like that and is no loss. It moves the refs of the snapshot to
   `caos/stack/refs-before-<time>.<letters>`. For an earlier moment, say after a mistake, add that
   time (`20261225T163000`, UTC).

   `OFFSITE_HAVE` is a time ten minutes before the snapshot was started, in the same form.
   Only the copies since then are read, not the up to 60,000 since the last full one.

   ```
   OFFSITE_KEY=<the copy>/caos/offsite.key OFFSITE_TARGET=s3://<bucket>/store \
     OFFSITE_HAVE=<time> offsite.sh restore <the copy>/caos/stack/git
   ```

   The copies are encrypted, and the key is only on the data disk and in its snapshots. So
   a snapshot is needed too: take one right after the key is made. The key has to stay the
   same. If it must change, keep the old one beside it until its copies are gone.

   The server's role may only write there. `create.sh offsite-read <bucket> on` lets it
   read before this, and `off` ends that. Compare the number of refs with what you expect.
   After a restore the copying starts a new chain: remove `/var/lib/caos-offsite` if this
   machine copied before.
6. Stop `caosd`. Unmount and detach the old disk, and keep it. Only then give the copy
   the label back (`e2label <device> caos-data`), mount it at `/data` and start `caosd`.
7. Put the new tickets into their secrets, never through a log or a terminal:
   `runner-ticket/server` (without `caos://`), `runner-ticket/registry`,
   `runner-ticket/redis`, `coglet-runner/ticket`, `cogora-hub/ticket` and
   `athena/ticket`, all under `daveey-caos/`. Runner machines read theirs at boot, so
   replace them. The other clients must load the new ticket too.
8. Read one coglet and run one small job.
9. Tell whoever keeps a copy of their own data here, Cogora first: the server went
   back in time, and their copy must start again under a new name.

Reading the disk is slow at first, because AWS fetches a block when it is first
read. All of 6.3 GB took 19 minutes. The server works meanwhile.

## Packing the old files of the store

`pack.sh` puts the store's old single files into packs every hour (`pack.nix`), and later
removes the files. It runs only while `/data/caos/pack-allowed` is there. `create.sh pack-alarm`
makes the alarm that says when no round has ended well for three hours.

- After a failed run, a `systemctl stop caos-pack` in the middle of one, or a power cut the
  file is called `pack-stopped` or `pack-running`, and nothing runs any more. Look into
  `journalctl -u caos-pack`, then rename it to `pack-allowed`.
- To switch packing off: `systemctl stop caos-pack.timer`, which lets a run in progress end.
  Until the next start of the machine, that is; for good, also delete `pack-allowed` once
  `caos-pack` is inactive. During a run that does nothing: the file comes back after it.
- To check the store by hand without a run in between: `flock /data/caos/stack/pack.lock git fsck ...`.
- Before the server goes back to a version from before the packs with a `.keep`, first
  `systemctl stop caos-pack.timer caos-pack`: that version's `stack/explode-packs` takes every
  pack apart, and a run beside it could remove files that have just become the only copy.
