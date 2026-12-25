# Runner machines of the fork's own server

Two auto-scaling groups in daveey-caos's AWS account, beside its server:

| group | machines | what each runs |
|---|---|---|
| `daveey-caos-runner` | 0 to 3 m7i.4xlarge, 200 GB | `runner-fork`: container jobs, 8 at a time |
| `daveey-caos-coglet-runner` | 0 or 1 m7i.large, 30 GB | `coglet-runner-fork`: Wasm coglets |

As in production, a machine boots a bare NixOS image and switches itself to the
revision in an SSM parameter, takes its tickets from Secrets Manager and its system
from a private Nix cache, has no open port, and is reached over SSM.

Different from production: the container group follows the work.

* **More.** Each minute the server reports how many container jobs have no slot
  (`../queue-metric.nix`). After two such minutes an alarm adds a machine, or two for
  nine jobs and more. The server's own slots take the first jobs.
* **Fewer.** A machine without a job for 30 minutes stops taking jobs, waits for one
  that arrived at that moment, and removes itself (`../configuration.nix`). AWS never
  chooses one, because **a runner that is removed with a job makes the server wait for
  that job forever**. The same holds when you remove one by hand: drain it first with
  `docker kill --signal USR1 caos-runner` and wait until that container is gone.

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
3. On the server, make the cache key, and commit the public half as
   `prod/runner-fork/nix-cache.pub`:

   ```sh
   umask 077
   nix key generate-secret --key-name daveey-caos-1 > /root/nix-cache.key
   nix key convert-secret-to-public < /root/nix-cache.key
   aws secretsmanager put-secret-value --region us-west-2 \
     --secret-id daveey-caos/nix-cache-signing-key --secret-string file:///root/nix-cache.key
   ```

   The role on the server may read that secret but not write it, so give it
   `PutSecretValue` for this step or run the last command with another role.
4. On the server, with runner tickets on, write the tickets without printing them:

   ```sh
   for s in server registry redis; do
     aws secretsmanager put-secret-value --region us-west-2 \
       --secret-id daveey-caos/runner-ticket/$s --secret-string "$(caosd runner-ticket $s)" >/dev/null
   done
   ```

   For the coglet runner, `daveey-caos/coglet-runner/{ticket,runtime-id,cogora-token}`.
5. Import `prod/runner-fork/queue-metric.nix` in the server's role.
6. Do "A new revision", then `tofu apply`. Try one machine by hand first:
   `aws autoscaling set-desired-capacity --auto-scaling-group-name daveey-caos-runner --desired-capacity 1`.

## A new revision

The server and the container runners must run the same one.

1. On the server, build the runner's system and put it into the cache:

   ```sh
   nix build github:softmax-universe/daveey-caos/$REV#nixosConfigurations.runner-fork.config.system.build.toplevel
   nix copy --to "s3://daveey-caos-767406518141?region=us-west-2&secret-key=/root/nix-cache.key" ./result
   ```

2. Stop `caosd`, so that no runner can claim a job, and remove each container runner
   with `aws autoscaling terminate-instance-in-auto-scaling-group --instance-id <id>
   --should-decrement-desired-capacity`.
3. Write `$REV` to `/daveey-caos/deployed-revision`, switch the server, start `caosd`.
   New machines boot the new revision.

The coglet runner follows cogora instead. Upload the binary as `cogorad/<commit>` to
the bucket, write `<commit> <sha256>` to `/daveey-caos/cogorad-release`, and
`systemctl restart coglet-runner` on the machine. Its coglets continue from Chaos.
