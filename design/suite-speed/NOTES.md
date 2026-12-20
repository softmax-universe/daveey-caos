# Test-speed investigation notes (2026-11-09 night)

## base1 — CAOS_SALT cold, unchanged tree (no rust rebuild)
- total 8m28s; test phase 449s; bring-up ~60s
- sum of per-test times 3046s; max-parallel 8 -> 380s floor
- CPU during tests: 35% us, 26% sy, 34% idle (16 cores)
- sampled busy CPU: rustc 31%, git 20% (receive-pack connectivity rev-list 12%),
  go 13% (+link 3%), podman 10%, server 6%, caos 4%
- slowest: git-import 253, stack-publish 213, mcp-serve 153, stack-merge-to-master 134,
  tree-map 128, stack-sync 128, root-tools 124, unit-clippy 117, actor 107

## Findings
1. git-import: 30k-commit push = 30s of 58s locally. FIXED ("tests/git-import: overflow a 1 MiB stack"): 1 MiB stack, 8k commits. 58->23s local, 253->76s in suite.
2. cargo bake misses: jobs run `check/clippy --all-targets` and `build -p` (dep jobs) but
   bake warmed only check/clippy without --all-targets + test --no-run. caos-iroh's dev-dep
   (tempfile) adds bitflags/std, fastrand/default, rustix -> iroh stack re-fingerprinted.
   caos-iroh dep job = 68-101s, on the critical path of unit-clippy, unit-test, unit-doc.
   FIX in progress (bake.nix). Cost: bake 467MB -> 700MB+ zstd; first use of a new cargo
   image pays a conversion (~150s once per lockfile change).
3. server ticket race: `GET /result` read pending, then checked live set -> "server restarted"
   when the ticket finished in between. Failed std-files in run2. Open PR #405 fixes it
   (with tests); the overnight commit for it was dropped in favor of #405.
4. Go: primed GOCACHE works (0.7s/build in image) — not the problem.
5. container start ~110ms in dev stack — not the problem.
6. clippy dep DAG is waste: clippy-driver wrapper is in members' fingerprint, so dep jobs'
   artifacts never satisfy clippy (verified in 2-crate ws). FIXED ("worker-cargo: clippy jobs do not wait for dependency artifacts").
7. Host redis 1.95 GB: 1.87 GB was dead v1 `caos:secrets:origins:*` lists (one had 7.9M items)
   + dead `caos:secrets:indexed:*`. Code says unread. BGSAVE every ~60s wrote 365 MB, AOF fsync
   stalls -> server redis read timeouts -> run3's host /wait 500'd after 9.6 min.
   DELETED by hand (UNLINK) -> 114 MB. Likely same on caosd-prod.
   /wait now retries reads for 60s ("server: /wait rides out a redis stall").
8. run2: 16.5 min total (bake rebuild ~7 min + first-use conversion of a bigger cargo image).
9. Local reference: cold `cargo clippy -p server -p worker-cargo --all-targets` incl. all deps:
   23s wall / 3.5 min CPU on 16 cores.
10. git: receive-pack connectivity `rev-list --objects --stdin --not --all` ~12% of busy CPU.
   Not fixed: refs must stay advertised to receive-pack (main.rs comment).
11. ROOT CAUSE of bake misses: worker image had no CC; bake ran under stdenv CC=gcc; blake3
   build.rs rerun-if-env-changed=CC -> blake3/iroh-relay/iroh rebuilt in every job reaching iroh.
   CC=gcc + full warm list -> 0 dep recompiles over 15 members x 6 commands ("std/cargo: set CC as the bake had it").
12. run4 (all but CC): 8m43, phase 476 (alphabetical tail: unit-test/unit-doc started at 380s).
    run5 (+CC): phase 369, sum 2338 (base 3046). total 8m37 (incl one-time cargo image push).
    run6 (trivial rust edit): 6m50 total, phase 359, bring-up ~50s.
13. Process CPU (run5): server 331u+280s, rustc 415, pigz/skopeo 370 (one-time cargo image),
    go 159u+112s (684 runs), git rev-list 59u+149s (532 runs), podman 120.
    ~1900 jobs per suite -> ~80ms server CPU/job.
14. Tail = long chain tests started late (alphabetical, max-parallel 8). Trying 24.
15. mcp-serve has 60s of deliberate sleeps (25+15+20) in serial stages.
16. max-parallel 24 (run7): phase 369 (= same), 2 load failures (chat-squash-publish wait-terminal, resident). Keep 8.
17. opt-level 2 for stack crates (run8): dev server CPU 145->121s/run, phase unchanged; +14s compile per edit. REVERTED.
18. procacct bug: counted lifetime CPU of long-lived procs (servers). Fixed to deltas. Dev server ~150s CPU/run (5%).
19. PODMAN is the bottleneck: trivial run 0.1s idle -> median 0.7s, p90 4s, max 15-48s under suite.
    disk: btrfs on dm-crypt, 84% full; 300KB write+fsync: median 6ms, p90 4.6s, max 20.8s under load.
    NVMe avg write latency 27ms at 146 MB/s. Writers: podman 38MB/s (layers.json rewrites, db.sql),
    conmon 19MB/s (ctr.log), caos get+runner 35MB/s (/cas/args materialization), redis 12MB/s.
    podman run+rm = ~55 fsyncs (40 in libpod sqlite db.sql + journal).
    prune (run10): 285->49 images, layers.json 800->300KB: no latency change. (store size not the lever)
    --log-driver none (run11): phase 386, noise.
    --transient-store + runroot on /dev/shm: hand test under load run+rm 1-2.5s -> 0.3-0.5s. run12 testing.
20. session-protocol compiled 18x per suite (183s CPU) via per-crate decomposition. Wall time small. Left.
21. 6617 loose refs, no packed-refs; connectivity check 0.45s -> 0.3s if packed.
    `stack/prune-dev-refs` now always finishes with `git pack-refs --all` (before, only
    `--alone` did, so the common non-alone bring-up left every ref loose), rejects
    unknown flags with a usage error (exit 2), and has `--pack-only`, which drops
    nothing and only packs. Script-only: no background loop in dev/stack-up (a loop
    would inherit the flock fd and needs its own care) and no Go test yet.

## Probes (probes/)
- runsuite.sh: `CAOS_PROBE_DIR=<dir> probes/runsuite.sh <name> [caos-test args]` — salted cold run + samplers.
- procacct.py: per-process user/sys CPU deltas by command (rustc/clippy split by crate) -> acct.txt.
- syssample.py: what the dev server's running threads are in.
- podlat.sh <dir> <test-stack container> <image>: trivial `podman run` latency every 5s.
- disklat.sh <dir>: nvme write MB/s, writes/s and ms per write every 5s.
- tree.py / crit.py / leaves.py / sched.py <trace.json> ...: views of
  `curl -s localhost:9090/status/<suite req>?all=1` (subtree, critical path, leaf
  durations over time, last-finishing tests).

## Results by run (test phase / total)
base1 449/8m28 (CAOS_SALT, no edit) · run4 476 · run5 369 · run6 359/6m50 (rust edit)
· run7 369 (max-parallel 24, 2 failures) · run8 357 (opt-level 2, reverted) · run9 361
· run10 502 (after image prune: re-pulls) · run11 386 (log-driver none) · run12 346
(transient runroot) · run13 437 (outlier) · run14 345/5m51 (final tree, stack up).

## Open lead (2026-11-10, morning)
22. The server's pre-receive hook (`loose::Staging::publish`, #414, landed 2026-11-09)
    calls `syncfs` TWICE PER PUSH. syncfs flushes every dirty page on the whole
    filesystem — here one btrfs holding the podman store, every container's upper
    layer, the nix volume and $HOME — so each push waits for everyone's writeback, and
    everyone's fsync waits behind it. ~140 pushes per suite run. Likely source of the
    4-20s fsync tails in 19. Not yet measured or changed.
    UPDATE: `Staging::publish` now fsyncs the staged files and the touched
    fan-out directories instead of `syncfs` (same ordering: data durable before
    any rename, names durable before return). `CAOS_LOOSE_TIMING=1` on the
    server makes the hook log per-phase times (fsync files / renames / fsync
    dirs) to the push's stderr, to confirm the win on the suite host.

## Night 2 (2026-11-10/11): a fair A/B, then the ref and test work

### Did night 1 do anything? (A/B, same client, same host stack, alternating)
- `--test-salt` (sub-runs stay cached): main 249/260/277/288s, night-1 stack
  254/263/271/267s. No difference: this mode never re-runs a cargo job, and
  its tail was mcp-serve and the stack-* tests, which night 1 did not touch.
- after a Rust edit (the edit loop): main 433/409s total (phase 392/375),
  night-1 stack 365/363s (phase 330/329). ~14% faster, from the cargo fixes.
- Both drifted up run over run: the cause was refs (below).

### The shared dev repo's refs were most of a turn
- llm-step's timing: each session push ~1.25s idle; a 7-call turn spent 11s of
  12.4s pushing. A one-commit push was 880ms: 118ms advertisement, 708ms
  server (450ms of it `rev-list --not --all` over 12,906 ref tips).
- Pruning the per-run namespaces (res, req, v3, v4, test branches) to 391
  refs: push 60ms, copy-tool alone 17s -> 4s, suite phase 268s -> 168s, total
  test time 1763s -> 896s.
- Refs come back ~325/run (res ~130, sessions ~140). Back-to-back runs on one
  tree: 2215 refs -> 954s total test time; pruned to 432 -> 713s.
- Done: dev/stack-up prunes (all, when alone; loose non-session refs >1h
  otherwise); the server sweeps refs/caos/res with refs/caos/req (600s).
- NOT done: session refs in a busy day. Stacks are resident for hours, so a
  stack rarely starts alone, and sessions can't be aged out safely while a dev
  stack may be serving a real cloud session. Options: tests delete the
  sessions they make; or interactive stacks leave a marker the prune honours.
  First slice: tests/mcp-serve now deletes its own session head and membership
  refs on EXIT. Second slice: tests/llm-record-http, tests/llm-subagent (its
  final or failing stage; the parent and the child) and tests/chat-offline do
  the same, each naming only the session keys its own worker generated. Last
  slice: tests/caos-session and tests/mcp-fork delete theirs on EXIT too, so
  every session-creating test now cleans up after itself.

### Tests (alone, before -> after)
- mcp-serve 125s -> 21s: gates instead of 60s of sleeps.
- actor 46s -> 20s: 4 concurrent writers, not 12 (rounds are sequential).
- git-import fixture 23s -> 15.5s: hard-linked damaged stores, 256 KiB/2000.
- create-squashed-stack 27s -> 7s, move-sed 20s -> 5s: cases in parallel.
- std-grep 24s -> 6s: calls at once.
- ordering, TRIED AND DROPPED (#454): start the longest tests first, from a
  durations file every stack shared. Phase 121s -> 116s, total test time up
  (694s -> 789s, the long tests contending); it only ever closes the gap to
  total work / 8 slots, which shrinks as tests do, and it added shared state.

### Findings, not done
- llm-step runs a response's tool calls one at a time (resume() takes
  pending.first()); each call is >= 2 sequential jobs. Concurrent independent
  calls would speed every LLM test and real sessions. Deep change.
- Go stages: `go run` compiles+links in every fresh container, ~0.5s idle per
  Go job (exec of the built binary: 3ms). Build each Go tool once, as
  std/rustc does for Rust tools.
  **Started (night 3):** `std/go-runtime` is a toolchain-free, non-resident
  image (git, coreutils, bash, CA certs, no `/worker`); a tool's expression is
  `std/go-build` -> `std/image-with-worker` onto it, so the program is compiled
  once per source edit and a job execs it. Migrated first, by frequency:
  `tree-map` and `rgrep/level` (one job per directory per grep, plus joins:
  the bulk of the 684 Go runs) and `move-sed`. A migrated tool must not need
  the `go` toolchain at run time, and must not read `worker1` (there is none;
  tree-map's `self` now only carries `worker1` when it has one). The multi-stage
  test workers `tests/move-sed` (each stage's curry forwards `base` only) and
  `tests/std-grep` are migrated the same way, so a test no longer pays `go run`
  once per stage; so is `tests/delta-protocol` (its worker only runs `caos`,
  and its one curry forwards `base` only), `tests/actor-ref` (its worker
  only runs `caos` and `git`, both on `std/go-runtime`, and it has no
  `worker1`), and `tests/flake-update` (its worker only drives
  `std/flake-update` through `caos`; the SUBJECT still needs nix, the test
  worker does not, and its curry forwards `base`, `test-salt`, `update` and
  `flake`), and `tests/sub-run` (its worker only runs `caos`, and its
  curries forward `base` only), and `tests/stack-sync-merge` (its worker only
  runs `caos` and `git`, both on `std/go-runtime`, reads no remote, and its
  curry forwards `base` only), and `tests/stack-merge-stages` (its worker
  only runs `caos`, holds no secret grant, and its curry forwards `base`,
  `test-salt` and `merge`), and `tests/stack-publish-merged` (its worker
  only runs `caos`, it reads no remote and holds no grant, and its curry
  forwards `base`, `test-salt` and `stack-publish`), and `tests/ci-status`
  (its worker only runs `caos`, it reads no remote and holds no grant, and
  its curry forwards `base` and `ci-status`), and `tests/github-batch` (its
  worker only runs `caos`, every remote is a `.invalid` host so it holds no
  grant and reaches no GitHub, and its curry forwards `base`, `test-salt` and
  `github`), and `tests/create-squashed-stack` (its worker only runs `caos`,
  it reads no remote, and its curry forwards `base`, `test-salt` and `squash`;
  there is no `worker1`), and `tests/model-anthropic` (its worker only runs
  `caos`, serves a stand-in API over `net/http` and holds no secret grant, and
  its curry forwards `model` only; there is no `worker1`), and
  `tests/model-openai` (its worker only runs `caos`, serves a stand-in API
  over `net/http` and holds no secret grant, and its curry forwards `model`
  only; there is no `worker1`).
  Not yet migrated: the git tools (`stack-*`, `ci-status`, `import-source`,
  `publish-source`, `create-squashed-stack`) and `github`, which hold or reach
  the `github-token` grant (a grant is a test on the tool's tree, so moving
  them changes what a reader must approve: do those together with a
  `secrets-push`), and the test workers, which are scripts curried onto
  `std/go` by their `.caos-expr`.
- Edit loop: a new caos binary -> new cache namespace -> every Rust std tool
  (llm-step, llm-call, file tools, bash-tool...) rebuilt from unchanged
  sources, ~20s each. A test naming several waited for them one at a time:
  root-tools spent 75s evaluating before it ran.
- max-parallel 16: everything ~2x slower and mcp-serve failed; keep 8.
- #444 regressed the /result restart race (fixed again on this stack).
- The edit loop's long pole is evaluation before tests run: git-import evaluated
  for 126s (a 33s cargo build, then a 91s flake-builder job that was a registry
  hit, so the time is unexplained: the server and runner logs have no
  timestamps, which made it impossible to attribute).
- The other agent's TRIM/LUKS work coincided with a ~1.5x slowdown of every
  test between ~00:15 and ~01:25, on unchanged trees; A/Bs alternate, so they
  stayed fair, but absolute numbers from that hour are inflated.

### Run log (test phase / total test time)
round 1 (--test-salt, alternating): main 249/260/277/288, stack 254/263/271/267
round 2 (edit loop): main 392/375, stack 330/329 (totals 433/409 vs 365/363)
after hand prune: 168 (sum 896); v15 121 (694); with ordering (dropped) 116 (789)
v19 after prune 113 (713); with 2215 refs 143 (954)
round 3 (prune before each, slow-machine hour): v19 171/171, tip 174/134
tip, edit loop: 210 (total 242), 78/78 but the edit's own unit-fmt.
