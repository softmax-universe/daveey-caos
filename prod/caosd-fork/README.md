# daveey-caos: the server of this fork

One machine, set up with `create.sh` (its header says how) and configured in
`configuration.nix`. All state is on the data disk, label `caos-data`, mounted at
`/data`. It is snapshotted every hour (24 kept) and every day (7 kept).

## Restore the data disk from a snapshot

Tested on 2026-12-25 on another machine with a real hourly snapshot: 80 seconds
from asking for the volume to the first good answer, `git fsck` clean, every
object of the current tree of 11 coglets intact. That covers steps 1 to 5 and a
server started on the copy. Steps 6 to 9 have not been done on this server yet.

What it does not bring back: anything written after the snapshot. An hourly
snapshot took 30 minutes to 2 hours to complete, so that can be about 2 hours.

1. Take the newest snapshot of the data disk whose state is `completed`.
2. Make a volume of it in the zone of the machine, and wait until it is
   `available`:

   ```
   aws ec2 create-volume --snapshot-id <snapshot> --availability-zone <zone> \
     --volume-type gp3 --encrypted
   ```

3. Attach it. It is `/dev/disk/by-id/nvme-Amazon_Elastic_Block_Store_<volume id
   without the dash>`; do not go by the label, the old disk has the same one.
   Mount it somewhere else than `/data`, and see in `findmnt` that it is the copy.
4. Before anything starts on it: move `caos/stack/iroh` and
   `caos/stack/iroh-runner` in the copy aside. They hold the keys of the tickets as
   of the snapshot, revoked ones too. The start makes new keys. Two listeners with
   one key must never be online together.
5. `git fsck --full --no-dangling` on the store in the copy. Compare the number of
   refs with what you expect.
6. Stop `caosd`. Unmount and detach the old disk, and keep it. Mount the copy at
   `/data` and start `caosd`.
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
