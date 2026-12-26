# Runner machines of the fork's own server

Two auto-scaling groups in daveey-caos's AWS account, beside its server:

| group | machines | what each runs |
|---|---|---|
| `daveey-caos-runner` | 0 to 3 m7i.4xlarge, 200 GB at 500 MB/s | `runner-fork`: container jobs, 8 at a time, and 3 nix jobs |
| `daveey-caos-coglet-runner` | 2 to 4 m7i.large, or none, 30 GB | `coglet-runner-fork`: Wasm coglets |

As in production, a machine boots a bare NixOS image and switches itself to the
revision in an SSM parameter, takes its tickets from Secrets Manager and its system
from a private Nix cache, has no open port, and is reached over SSM.

Nix jobs (`required-nix=true`: every flake build) go to a second runner on the same
machine, `caos-nix-runner`. Production has one machine for them, whose disk stays. Here
their store is on the machine's own disk and goes with it. A new machine first copies
the core of the commits in `/daveey-caos/core-revisions` from the Nix cache
(`../store-fill.nix`), so its first build needs no compiling of dependencies. It also
fetches the large worker images that the other machines run, for at most three minutes
(`../image-fill.nix`). All nix jobs of a machine together get at most 300 of the disk's
500 MB/s, so that the containers of other jobs still start while one writes a lot.

Different from production: the groups follow the work. The container group:

* **More.** Each minute the server reports how many container and nix jobs have no slot
  (`../queue-metric.nix`). After two such minutes an alarm adds a machine, or two for
  nine jobs and more. The server's own slots take the first jobs. With no machine at
  all, another alarm acts after one such minute. And one adds a machine when the
  processors of the group were 65% busy for two minutes: heavy jobs fill them while
  slots are still free. When one machine alone was 85% busy for three minutes, one adds
  a machine too, but only to a group at its minimum.
* **Fewer.** Jobs are spread over all machines, so none is idle for long. Each machine
  asks the server every minute whether the others could do all the work with a quarter
  of their slots to spare, and of their processors, judged by its own load. After 15
  such minutes one of them, the least busy first, takes no more jobs, finishes those it
  has and removes itself; if jobs wait before that, it stays (`../configuration.nix`). AWS never chooses one, because **a runner
  that is removed with a job makes the server wait for that job forever**.

To remove one by hand, let it finish first: on the machine, `touch
/run/caos-shrink/leaving` and `docker kill --signal USR1 caos-runner caos-nix-runner`. It removes
itself once its jobs are done, or stays if jobs wait. Workers that stay for later jobs
(`../../../design/daemons.md`) end with their job too, if their image was built with a
`caos` that knows the signal; older ones keep the machine until something else ends them.

The coglet group keeps the average CPU near 50% and the memory of its fullest machine near
70%, whichever needs more machines. Its machines share 8 fixed runtimes out
among them, so the coglets stay with their runtime while machines come and go
(`../../coglet-runner/configuration.nix`). It may have as many machines as
`coglet_runner_max` says; 0, the default, means none.

**Coglets on the container runners** are possible too, with `-var runner_coglets=true` at each
apply. It is off, because the coglet group does the same for less. What changes with it, for
machines that boot afterwards (`runner-fork-coglets`):

* They run the runtimes `runner-1` to `runner-3` beside their container jobs. Add these to
  `runtime-ids` and with `cogorad add-runtime` first.
* They take no nix jobs, whose builds would keep the coglets from the CPU. **Another machine
  has to take those first, or no flake build runs any more.**
* One machine is always there, about $600 a month for an m7i.4xlarge. The group could
  otherwise shrink to none, and then the coglets would stand still.

To turn it off, take the coglets of those runtimes back in Cogora, apply without the
variable, and let the machines leave as described above.

The machines are in the server's subnet and reach it at its private address, although
the tickets name the public one (`../server-address.nix`): AWS charges for traffic to a
public address. `iptables -t nat -L caos-server -v -n` on a machine shows whether it is used.

## First time

1. The state bucket, once:

   ```sh
   aws s3api create-bucket --bucket daveey-caos-tofu-767406518141 --region us-west-2 \
     --create-bucket-configuration LocationConstraint=us-west-2
   aws s3api put-bucket-versioning --bucket daveey-caos-tofu-767406518141 \
     --versioning-configuration Status=Enabled
   ```

2. `tofu init -backend-config=bucket=daveey-caos-tofu-767406518141 -backend-config=region=us-west-2`,
   then `tofu apply -var runner_max=0`. This makes everything except machines.
3. The Nix cache, without which each new machine compiles its system itself for about
   ten minutes. Fill it once (step 1 of "A new revision"); that also makes the key pair.
   Commit the public half, which is in the log, as `prod/runner-fork/nix-cache.pub`, and
   `tofu apply` again.
4. On the server, with runner tickets on, write the tickets without printing them:

   ```sh
   for s in server registry redis; do
     aws secretsmanager put-secret-value --region us-west-2 \
       --secret-id daveey-caos/runner-ticket/$s --secret-string "$(caosd runner-ticket $s)" >/dev/null
   done
   ```

   Write the runner token to `daveey-caos/runner-ticket/token` and
   `daveey-caos/coglet-runner/token` ([prod/README.md](../../README.md), "The fork's
   own server").

   For the coglet runners, `daveey-caos/coglet-runner/{ticket,runtime-ids,cogora-login}`.
   Each runtime also needs `cogorad add-runtime` in Cogora.
5. Do "A new revision", then `tofu apply`. Try one machine by hand first:
   `aws autoscaling set-desired-capacity --auto-scaling-group-name daveey-caos-runner --desired-capacity 1`.

## A new revision

The server and the container runners must run the same one.

1. Fill the cache. A machine builds the systems of `$REV`, signs and uploads them, and
   ends itself (`cache.tf`):

   ```sh
   aws ssm put-parameter --region us-west-2 --overwrite --name /daveey-caos/cache-revision --value $REV
   aws ec2 run-instances --region us-west-2 --launch-template LaunchTemplateName=daveey-caos-cache
   ```

   It also builds the core of each commit in `/daveey-caos/core-revisions`, with spaces
   between. Put those there that jobs pin; a commit with the same Rust dependencies as
   one of them needs no entry of its own.

   The newest log below `s3://daveey-caos-767406518141/cache-log/` says whether it worked.

2. Stop `caosd`, so that no runner can claim a job, and remove each container runner
   with `aws autoscaling terminate-instance-in-auto-scaling-group --instance-id <id>
   --should-decrement-desired-capacity`.
3. Write `$REV` to `/daveey-caos/deployed-revision`, switch the server, start `caosd`.
   New machines boot the new revision.

The coglet runners follow cogora instead. Upload the binary as `cogorad/<commit>` to
the bucket, write `<commit> <sha256>` to `/daveey-caos/cogorad-release`, and
`systemctl restart coglet-runner-fetch` on each machine. The coglets continue from Chaos.

## The Macs

The Mac mini and the MacBook Pro run the CAOS Runner app against the shared
caosd-prod, and take the `host://daveey/darwin-arm64/...` jobs that Athena sends
there. A runner asks one server for jobs, so they move **together with Athena**: a
Mac that moves alone gets nothing, and Athena's Mac jobs then wait forever.

1. A container job has passed on a Linux runner here. Athena has a worker for this
   server beside the one for caosd-prod, with the client ticket and the profile
   prefix, protocol and signing keys that the Macs use today.
2. On each Mac, start a second runner beside the present one, with the ticket file of
   this server, the runner token (`CAOS_RUNNER_TOKEN_FILE`, mode 600) and its own
   `CAOS_MACOS_WORK_ROOT`, `CAOS_MACOS_CACHE_ROOT` and
   `CAOS_MACOS_CONTROL_SOCKET`. The lock file lies beside the cache root, so two can
   run. Give it one slot, and run one job of each kind: xcode, gui, macbook and
   iphone-paired. Not tried yet.
3. Everything in Athena that sends Mac jobs uses this server: the worker fleet, the
   hub's `caos://` hosts and the host gateway. New jobs come here.
4. When the old runner has no job, drain it from the app, stop it, and give the new
   one all slots (mini: 6 xcode and 1 gui; MacBook: 1 macbook and 1 iphone-paired).

Back: point Athena at caosd-prod again and start the old runner, whose settings stay
where they are. The Macs get the server ticket and the runner token, never the redis or
registry ticket.
