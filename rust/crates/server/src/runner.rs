//! The runner protocol: pull-based dispatch (see `design/runner-protocol.md`).
//!
//! Anything that can run work long-polls `POST /runner/poll` with its
//! *required args* — name → oid pairs a job's ArgTree top level must match
//! exactly. The server never starts, stops, or counts workers: the set of
//! parked polls *is* the available capacity, and dispatch is matching pending
//! jobs against hanging polls. A poll is answered with a job, `idle` (its TTL
//! ran out — the runner's cue to exit or re-poll), or `exit` (eviction: a
//! pending job matches the runner's lineage but not the runner, so it should
//! die and let its parent poll). Results come back via `POST /runner/result`,
//! keyed by (req, nonce); the first post per nonce wins.
//!
//! [`dispatch`] is the compute pipeline's entry: it enqueues the job, waits on
//! a per-dispatch channel, and handles the two timeouts — a job no runner
//! claims fails 503 after [`pending_timeout`]. A claimed job has NO execution
//! deadline: it runs until its result arrives (a forced requeue would race a
//! fresh worker against the still-running one; dead-worker detection is
//! future work).
//!
//! A job carrying the reserved `affinity` entry is KEYED (design/daemons.md): the
//! first one claimed makes its runner the key's OWNER, and every other job for
//! the key queues for that owner and for nobody else, whether the owner is parked
//! or busy. The owner holds a LEASE that its runner renews from a thread of its
//! own. A lapse is how a dead owner is noticed: it fails the job in flight and
//! hands the queue back to the pool.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use sha2::{Digest, Sha256};

use crate::cancel::{cancelled_error, same_call, Call, CancelOutcome};
use crate::histogram::ByProbe;
use crate::HttpError;

/// A runner's required args / a job's ArgTree top level: name → git oid.
type ArgTree = BTreeMap<String, String>;

/// Server-bound native executable identity, distinct from the base rendezvous.
pub(crate) const NATIVE_IDENTITY_ARG: &str = "required-native-worker-image";

pub(crate) fn is_native_base(image: &str) -> bool {
    image
        .strip_prefix("docker://")
        .unwrap_or(image)
        .starts_with("unforged@sha256:")
}

pub(crate) fn valid_native_image(image: &str) -> bool {
    image
        .strip_prefix("native@sha256:")
        .is_some_and(|digest| valid_hex(digest, 64))
}

struct NativeIdentity {
    required: ArgTree,
    image: String,
    until: Instant,
    sequence: u64,
}

fn native_scope_matches(required: &ArgTree, entries: &ArgTree) -> bool {
    let mut unbound = entries.clone();
    unbound.remove(NATIVE_IDENTITY_ARG);
    matches(required, &unbound)
}

/// Resolve before cache access. Advertisements are leases, not permanent names.
/// Busy workers remain discoverable so overlapping calls can join their flight.
pub(crate) fn native_identity(entries: &ArgTree) -> Result<String, HttpError> {
    let st = lock();
    discover_native(&st, entries)
}

fn discover_native(st: &State, entries: &ArgTree) -> Result<String, HttpError> {
    let now = Instant::now();
    st.native_identities
        .iter()
        .filter(|identity| {
            identity.until > now
                || st.jobs.values().any(|job| {
                    matches!(job.phase, Phase::Inflight)
                        && job.image_ref == identity.image
                        && native_scope_matches(&identity.required, &job.arg_entries)
                })
        })
        .filter(|identity| native_scope_matches(&identity.required, entries))
        .max_by_key(|identity| (identity.required.len(), identity.sequence))
        .map(|identity| identity.image.clone())
        .ok_or_else(|| {
            HttpError::new(
                503,
                "no native worker with a known executable digest; refusing sentinel fallback",
            )
        })
}

fn poll_identity(value: &serde_json::Value) -> Result<Option<String>, HttpError> {
    match value {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(image) if valid_native_image(image) => Ok(Some(image.clone())),
        serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_)
        | serde_json::Value::Array(_)
        | serde_json::Value::Object(_) => Err(HttpError::new(
            400,
            "worker_image must be native@sha256:<64 lowercase hex digits>",
        )),
    }
}

/// How long a job may sit unclaimed before the dispatch fails 503. New capacity
/// may register meanwhile (a kicked runner's parent, a fresh runnerd slot).
/// Default 60s; a deployment whose pool is deliberately small relative to its
/// job lengths (e.g. a few slots feeding one local LLM) overrides with
/// CAOS_PENDING_TIMEOUT_SECS so queued work waits patiently instead of 503ing.
fn pending_timeout() -> Duration {
    static SECS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    Duration::from_secs(*SECS.get_or_init(|| secs_from_env(PENDING_TIMEOUT_VAR).unwrap_or(60)))
}

/// Fast-fail grace for `host://…` jobs when the target pool has zero live
/// capacity (no matching non-generic parked poll, no unexpired `repoll_grace`,
/// and no `Phase::Inflight` job on that pool). Prevents a dead host runner
/// (e.g. a wedged Mac Mini) from holding jobs pending for `CAOS_PENDING_TIMEOUT_SECS`
/// (often 3600s). Set `CAOS_EMPTY_HOST_POOL_TIMEOUT_SECS=0` to disable fast-fail.
fn empty_host_pool_timeout() -> Duration {
    static SECS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    Duration::from_secs(
        *SECS.get_or_init(|| secs_from_env(EMPTY_HOST_POOL_TIMEOUT_VAR).unwrap_or(30)),
    )
}

fn host_pool_has_capacity(st: &State, job: &Job, now: Instant) -> bool {
    // Pool names, not `image_ref`: `required-mac` profiles share one
    // `native@sha256:…` binary.
    let nix_true_oid = pool_oid(caos_world::REQUIRED_NIX_VALUE);
    let pool = classify_job_pool(st, job, &nix_true_oid);
    st.parked.iter().any(|p| {
        !p.required.is_empty() && now < p.matchable_until && matches(&p.required, &job.arg_entries)
    }) || st
        .repoll_grace
        .iter()
        .any(|(name, exp)| *exp > now && name == &pool)
        || st.jobs.values().any(|other| {
            matches!(other.phase, Phase::Inflight)
                && classify_job_pool(st, other, &nix_true_oid) == pool
        })
}

fn empty_host_pool_expired(st: &State, job: &Job, now: Instant, grace: Duration) -> bool {
    !job.allow_generic
        && !grace.is_zero()
        && matches!(job.phase, Phase::Pending { .. })
        && now.saturating_duration_since(job.since) >= grace
        && !host_pool_has_capacity(st, job, now)
}

const MAX_RUNNING_VAR: &str = "CAOS_MAX_RUNNING_PER_KEY";
const MAX_WAITING_VAR: &str = "CAOS_MAX_WAITING_PER_KEY";
/// After how many idle seconds an owner is told to leave though no job waits for
/// its slot; unset or 0 is never. For runner machines that come and go: a machine
/// that wants to leave tells its workers to end, but the `caos` in an older image does
/// not know that signal, and such a worker would hold its machine for good. Only the
/// server can end an idle one without the risk that a job is just on its way to it.
const OWNER_IDLE_MAX_VAR: &str = "CAOS_OWNER_IDLE_MAX_SECS";

const PENDING_TIMEOUT_VAR: &str = "CAOS_PENDING_TIMEOUT_SECS";
const EMPTY_HOST_POOL_TIMEOUT_VAR: &str = "CAOS_EMPTY_HOST_POOL_TIMEOUT_SECS";
const HOST_INFLIGHT_TIMEOUT_VAR: &str = "CAOS_HOST_INFLIGHT_TIMEOUT_SECS";
const LEASE_VAR: &str = "CAOS_LEASE_SECS";
const JOB_SILENCE_VAR: &str = "CAOS_JOB_SILENCE_SECS";
const LEASE_START_VAR: &str = "CAOS_LEASE_START_SECS";
const EVICT_AFTER_IDLE_VAR: &str = "CAOS_EVICT_AFTER_IDLE_SECS";
const EVICT_AFTER_IDLE_MAX_VAR: &str = "CAOS_EVICT_AFTER_IDLE_MAX_SECS";
/// Every setting read with [`secs_from_env`], for [`check_limits`].
const SECS_VARS: [&str; 8] = [
    PENDING_TIMEOUT_VAR,
    EMPTY_HOST_POOL_TIMEOUT_VAR,
    HOST_INFLIGHT_TIMEOUT_VAR,
    LEASE_VAR,
    JOB_SILENCE_VAR,
    LEASE_START_VAR,
    EVICT_AFTER_IDLE_VAR,
    EVICT_AFTER_IDLE_MAX_VAR,
];

/// A number of seconds; unset or empty is `None`, which takes the default.
/// Anything else that is not a number is an error, as for a limit.
fn parse_secs(name: &str, value: Option<OsString>) -> Result<Option<u64>, String> {
    let value = value.unwrap_or_default();
    match value.to_str().map(str::trim) {
        Some("") => Ok(None),
        text => text
            .and_then(|text| text.parse().ok())
            .map(Some)
            .ok_or_else(|| format!("{name} must be a whole number of seconds, not {value:?}")),
    }
}

fn secs_from_env(name: &str) -> Option<u64> {
    parse_secs(name, std::env::var_os(name)).expect("checked at startup")
}

/// A limit from the environment; unset or 0 is no limit. Anything else that is
/// not a number is an error: a mistyped limit must not read as "none".
fn limit_from_env(name: &str) -> Result<Option<usize>, String> {
    let value = std::env::var(name).unwrap_or_default();
    parse_limit(&value).ok_or_else(|| format!("{name} must be a whole number, not {value:?}"))
}

/// Read the limits per key and the timeouts once at startup, so that a mistyped
/// one stops the server there instead of failing the requests that need it.
pub(crate) fn check_limits() -> Result<(), String> {
    limit_from_env(OWNER_IDLE_MAX_VAR)?;
    limit_from_env(MAX_RUNNING_VAR)?;
    limit_from_env(MAX_WAITING_VAR)?;
    for name in SECS_VARS {
        parse_secs(name, std::env::var_os(name))?;
    }
    Ok(())
}

fn parse_limit(value: &str) -> Option<Option<usize>> {
    match value.trim() {
        "" => Some(None),
        text => text.parse().ok().map(|n: usize| (n > 0).then_some(n)),
    }
}

/// Safety ceiling on unkeyed host (`host://…` or `required-mac`) jobs in
/// `Phase::Inflight`. Unlike Linux
/// Nix bakes (which run unbounded in containers), `runnerd --backend=macos`
/// enforces `CAOS_MACOS_JOB_TIMEOUT_SECS` (default 1800s) and posts failure on
/// timeout; if a Mac runner disappears (SIGKILL, reboot, or lost tunnel) while
/// holding an inflight job, failing after 2100s prevents a permanent zombie
/// `busy_slots` leak and unblocks the caller.
fn host_inflight_timeout() -> Duration {
    static SECS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    Duration::from_secs(*SECS.get_or_init(|| {
        secs_from_env(HOST_INFLIGHT_TIMEOUT_VAR)
            .filter(|&s| s > 0)
            .unwrap_or(2100)
    }))
}

fn host_job_inflight_expired(job: &Job, now: Instant, limit: Duration) -> bool {
    matches!(job.phase, Phase::Inflight)
        && !job.allow_generic
        && job.tenure.is_none()
        && now.saturating_duration_since(job.since) >= limit
}

/// Bounds of a request's priority (design/runner-protocol.md, "Priority").
/// [`clamp_priority`], where a request's priority enters the server, is the
/// only place they are applied; everything after it holds an in-range value.
pub(crate) const MIN_PRIORITY: i32 = -100;
pub(crate) const MAX_PRIORITY: i32 = 100;

/// A requested priority, clamped into range.
pub(crate) fn clamp_priority(priority: i64) -> i32 {
    priority.clamp(MIN_PRIORITY as i64, MAX_PRIORITY as i64) as i32
}

/// Waiting this long earns a job one point of priority, so a low-priority job
/// is not starved forever by a stream of urgent ones: the whole range, -100 to
/// 100, is crossed in a little over three hours.
const PRIORITY_AGING: Duration = Duration::from_secs(60);

/// `priority + floor(wait / PRIORITY_AGING)`, the wait measured from the job's
/// original `enqueued` (a requeue keeps it).
fn effective_priority(job: &Job, now: Instant) -> i64 {
    let waited = now.saturating_duration_since(job.enqueued);
    let periods = waited.as_secs() / PRIORITY_AGING.as_secs();
    job.priority as i64 + periods as i64
}

/// The order every choice among waiting jobs uses: highest effective priority
/// first, then oldest. Sort ascending, or take the minimum.
fn dispatch_order(job: &Job, now: Instant) -> (std::cmp::Reverse<i64>, Instant) {
    (
        std::cmp::Reverse(effective_priority(job, now)),
        job.enqueued,
    )
}

/// The metric's priority bands, by index: `high` (>0), `normal` (0), `low` (<0).
const PRIORITY_BANDS: [&str; 3] = ["high", "normal", "low"];

fn priority_band(priority: i32) -> usize {
    match priority.signum() {
        1 => 0,
        0 => 1,
        _ => 2,
    }
}

/// How long an owner's lease lasts after its runner last renewed it. The runner
/// renews every third of this, so three missed renewals are a lapse. Liveness
/// is the runner's own traffic and is never inferred from a job being slow.
fn lease_ttl() -> Duration {
    static SECS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    Duration::from_secs(*SECS.get_or_init(|| secs_from_env(LEASE_VAR).unwrap_or(15)))
}

/// How long a job's runner may be silent before the job fails. It says that it is
/// there every few seconds, so this only has to outlast a bad connection.
fn job_silence() -> Duration {
    static SECS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    Duration::from_secs(*SECS.get_or_init(|| secs_from_env(JOB_SILENCE_VAR).unwrap_or(120)))
}

/// The lease a NEW owner starts with: long, because the claiming poll is
/// usually runnerd's and the container that will renew it has yet to be pulled
/// and started. A container that dies at start posts its own failure (runnerd's
/// backstop), so this only has to outlast a cold start.
fn lease_start_ttl() -> Duration {
    static SECS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    Duration::from_secs(*SECS.get_or_init(|| secs_from_env(LEASE_START_VAR).unwrap_or(600)))
}

/// How long a resident owner must have been idle before a waiting job may evict
/// it. Without it, under pressure every owner was evicted the moment it parked,
/// and its instance's next message paid a cold start: more load, so more
/// waiting jobs, so more evictions. The same trade as a warm container's idle
/// TTL in `caos runner` (keep it about as long as a restart costs), set longer
/// because a resident worker's restart also loses what it built up. A waiting
/// job still gets its slot, at most this much (plus the one-second sweep)
/// later. Override with CAOS_EVICT_AFTER_IDLE_SECS; 0 evicts at once.
fn evict_after_idle() -> Duration {
    Duration::from_secs(secs_from_env(EVICT_AFTER_IDLE_VAR).unwrap_or(5))
}

/// The longest idle period an image may ask for with its own
/// `CAOS_RESIDENT_IDLE_SECS`, which its runner sends with each result that
/// keeps the instance (`evict_after_idle_secs`). A longer ask is cut to this:
/// the image decides how long a restart costs it, the server decides how long a
/// waiting job may be kept from a slot. Override with
/// CAOS_EVICT_AFTER_IDLE_MAX_SECS.
fn evict_after_idle_max() -> Duration {
    Duration::from_secs(secs_from_env(EVICT_AFTER_IDLE_MAX_VAR).unwrap_or(3600))
}

/// A poll stops matching this close to its TTL, so a job isn't handed to a
/// connection the runner is about to abandon. Proportional for short polls
/// (a fifth of the TTL), capped at this for long ones.
const MAX_POLL_MARGIN: Duration = Duration::from_secs(1);

/// Bounds on a poll's TTL (a runner asking for more just re-polls; one asking
/// for less is effectively an immediate-or-nothing check).
const MIN_POLL_TTL: Duration = Duration::from_millis(10);
const MAX_POLL_TTL: Duration = Duration::from_secs(300);

/// After a requeue, how long the job matches only non-generic polls (unless the
/// requeue names its own `defer_generic_ms`) — so a provision-style runner
/// doesn't immediately re-claim the job it just requeued.
const DEFAULT_DEFER_GENERIC: Duration = Duration::from_secs(10);

/// Shared secret runners present as `Authorization: Bearer <token>`. Unset =
/// auth disabled (single-tenant dev stack).
const TOKEN_ENV: &str = "CAOS_RUNNER_TOKEN";

/// What a parked poll is answered with.
enum PollReply {
    /// A matching job: the payload JSON to hand the runner.
    Job(String),
    /// Eviction: exit so your parent resumes polling.
    Exit,
}

/// What a dispatch is answered with (over its per-dispatch channel).
enum Outcome {
    /// The worker's `"<type> <hash>"` (possibly a `promise` the caller resolves).
    Done(String),
    /// The runner reported failure.
    Failed(String),
    /// The caller of the job's call cancelled it (`mod cancel`).
    Cancelled,
}

/// Messages delivered to the compute thread that owns an in-flight job. A
/// sub-run request is handled there because that thread owns the unhashed run
/// context; the rendezvous table retains only this channel, never the context.
enum DispatchEvent {
    /// Something worth recording happened to the job. Reported to the compute
    /// thread rather than written here because both sites ([`claim`] and
    /// [`result`]) run under the rendezvous lock, and a trace write is a redis
    /// round trip — one lock, held by everything, is not the place for network
    /// I/O.
    Note(Note),
    Outcome(Outcome),
    SubRun {
        arg_tree: String,
        reply: mpsc::Sender<Result<(), (u16, String)>>,
    },
}

/// A git object hash, in the one form this server writes and accepts.
///
/// Checked where a runner's word becomes a record: the value ends up in a trace
/// entry and is handed back through `/status` as something to `caos get`, so a
/// malformed one would be a piece of junk that outlives the run that posted it.
fn is_object_hash(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A traceable fact about a job, on its way to the compute thread that owns it.
pub(crate) enum Note {
    /// A runner claimed the job and the work is now under way. A requeued job
    /// claims again and says so again: that is two real starts, and the record
    /// keeps the latest.
    Started,
    /// The worker left perf data at `/cas/out-trace`, by hash. Deliberately NOT
    /// part of the result: a result is content-addressed and keys everything
    /// downstream of it, so timings and cache statistics inside one would make
    /// every consumer miss whenever they changed. Out of band is the point.
    OutTrace(String),
}

/// A hanging `POST /runner/poll`, parked until matched, kicked, or expired.
struct ParkedPoll {
    /// Monotone arrival id: the last word between equally specific polls goes to
    /// the largest (LIFO: concentrate work on a hot runner, let the tail idle out).
    id: u64,
    /// The machine that asks, if its runner says how loaded it is. Between
    /// equally specific polls the one with the most free processors wins
    /// ([`free_processors`]).
    machine: Option<Machine>,
    required: ArgTree,
    /// The required sets of the runner's ancestors (outermost first). A pending
    /// job nothing matches kicks the deepest poll whose lineage could serve it.
    lineage: Vec<ArgTree>,
    /// Stops matching here — the TTL minus a margin, so a job isn't handed to
    /// a connection the runner is about to abandon.
    matchable_until: Instant,
    reply: mpsc::Sender<PollReply>,
    /// Set on the poll of a key's OWNER: the tenure it polls on behalf of. Such
    /// a poll is answered only from that owner's queue.
    tenure: Option<String>,
}

/// What a poll says about the machine it comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Machine {
    /// The same for every runner on the machine.
    id: String,
    /// Processors that nothing used in the seconds before the poll, in thousandths.
    free_millicpus: i64,
}

/// The `machine` of a poll's body; absent from a runner that cannot tell.
fn poll_machine(v: &serde_json::Value) -> Result<Option<Machine>, HttpError> {
    if v.is_null() {
        return Ok(None);
    }
    let bad = || HttpError::new(400, "machine must be {id, free_millicpus}");
    let free = v["free_millicpus"].as_u64().ok_or_else(bad)?;
    Ok(Some(Machine {
        id: v["id"].as_str().ok_or_else(bad)?.to_string(),
        free_millicpus: i64::try_from(free).map_err(|_| bad())?,
    }))
}

/// For this long a job is not in its machine's own numbers yet, or not in full.
const JOB_SETTLES: Duration = Duration::from_secs(20);

/// What such a job is taken to use, in thousandths of a processor, so that jobs
/// that arrive together do not all go to the machine that was free a moment ago.
const NEW_JOB_MILLICPUS: i64 = 2000;

/// How many processors the machine of `poll` has free, in thousandths, less what
/// the jobs it was just given will use. A machine that says nothing counts as
/// having none free, so it gets a job before one that is overloaded.
fn free_processors(st: &State, poll: &ParkedPoll, now: Instant) -> i64 {
    let Some(machine) = &poll.machine else {
        return 0;
    };
    let new_jobs = st
        .jobs
        .values()
        .filter(|job| {
            matches!(job.phase, Phase::Inflight)
                && job.machine.as_ref() == Some(&machine.id)
                && now.saturating_duration_since(job.since) < JOB_SETTLES
        })
        .count();
    machine.free_millicpus - NEW_JOB_MILLICPUS * new_jobs as i64
}

/// A dispatched job's lifecycle phase.
enum Phase {
    /// Waiting for a matching poll.
    Pending {
        deadline: Instant,
        /// While set (and in the future), only polls with ≥1 required key match.
        defer_generic_until: Option<Instant>,
    },
    /// A keyed job waiting in its owner's mailbox. No deadline: the pending
    /// timeout measures how long NO runner wanted a job, and this one has a
    /// runner that is alive and merely busy. If the owner goes away the job
    /// returns to `Pending` with a fresh deadline.
    Queued,
    /// Handed to a runner; runs until its result arrives. No execution
    /// deadline: a deadline + forced requeue races a fresh worker against the
    /// still-running one (nothing kills the old container), and duplicate
    /// 20-core bakes ground the machine. A runner that has died is noticed by
    /// its silence instead ([`Watch`]).
    Inflight,
}

/// One dispatched job, from enqueue to result.
struct Job {
    arg_tree: String,
    /// Docker-pullable image reference (always sent; warm runners ignore it).
    image_ref: String,
    /// The ArgTree's top-level name → oid map, what `required` matches against.
    arg_entries: ArgTree,
    /// Whether generic `required: {}` runners are allowed to claim or be
    /// evicted for this job. Permanent `false` for `host://…` and
    /// `required-mac` jobs (see [`allows_generic`]) so generic
    /// Linux container pools never claim or get kicked by macOS host work,
    /// including across `requeue()` and deadline boundaries.
    allow_generic: bool,
    /// Secrets this job is entitled to (design/secrets.md): name → value pairs
    /// the runner drops at `/secret/<name>`. Ride out of band in the payload,
    /// never in the ArgTree — so out of the cache key. Recomputed per dispatch,
    /// so a warm runner's follow-up jobs each carry their own.
    secrets: Vec<(String, String)>,
    /// Current rendezvous nonce; refreshed on requeue (first post per nonce wins).
    nonce: String,
    phase: Phase,
    enqueued: Instant,
    /// Scheduling urgency, clamped to [`MIN_PRIORITY`]..=[`MAX_PRIORITY`]; higher
    /// is dispatched sooner (see [`effective_priority`]). Pure scheduling
    /// metadata: never in the ArgTree, the cache key or single-flight identity.
    /// A deduped request that joins this job raises it to the max of the two.
    priority: i32,
    /// The keys it counts against, for the limits per key
    /// (`secrets::Context::clients`).
    clients: Vec<String>,
    /// When it last began to wait (enqueued, or requeued) or to run (claimed).
    since: Instant,
    /// The request it serves came from a prober, so its times are kept apart.
    probe: bool,
    /// The digests of the SecretReaderKeys its work counts for (`mod usage`).
    reader_digests: Vec<String>,
    /// A runner has taken it at least once, so it is counted as started.
    started: bool,
    events: mpsc::Sender<DispatchEvent>,
    /// `(base, affinity)` for a keyed job (see [`job_key`]).
    key: Option<String>,
    /// The tenure whose owner this job was handed to, once it has been.
    tenure: Option<String>,
    /// An eviction has already been issued for this job while it waited. It
    /// stops two idle owners from both leaving for one job: the first leaves
    /// slowly (SIGTERM, then a grace period), and the job is still pending
    /// when the second parks.
    kicked: bool,
    /// The [`Machine::id`] it was last handed to, if that said one.
    machine: Option<String>,
    /// The started call it is a part of (`mod cancel`).
    call: Option<Arc<Call>>,
}

/// The runner that owns one key: the only one that is ever handed a job for it.
struct Owner {
    key: String,
    /// The owner is gone if its lease is not renewed by then.
    lease_until: Instant,
    /// Whether it has renewed its lease yet. Until then its container may be
    /// starting, and only the runner of its first job can say that it is there.
    renewed: bool,
    /// Keyed jobs waiting for the owner, in arrival order. The next one handed
    /// out is chosen by [`dispatch_order`] when it is handed out, not kept in
    /// order here: aging moves effective priorities while jobs wait.
    queue: VecDeque<u64>,
    /// The job it is running, if any. A job and its owner are never both idle
    /// while the queue holds work.
    current: Option<u64>,
    /// The id of its parked poll, when it is between jobs.
    parked: Option<u64>,
    /// When it last finished a job and became idle; `None` while it has one.
    /// It may be evicted only once it has been idle for
    /// [`State::evict_after_idle`] (see [`evictable`]).
    idle_since: Option<Instant>,
    /// The image's own idle period, in place of [`State::evict_after_idle`]:
    /// what its runner sent with its last result that kept the instance, cut
    /// to [`evict_after_idle_max`]. `None` for an image that declares none.
    evict_after_idle: Option<Duration>,
}

/// The word of a runner that a job in flight is still with it. Only a runner that
/// promised it in its poll (`renews`) is held to it.
struct Watch {
    /// When its silence means that it is gone.
    until: Instant,
    /// Whether it has been heard. It starts nothing before, so a job of one that
    /// never was can go to another runner.
    heard: bool,
}

/// The rendezvous state: parked polls and dispatched jobs, one lock.
#[derive(Default)]
struct State {
    native_identities: Vec<NativeIdentity>,
    parked: Vec<ParkedPoll>,
    /// Jobs by dispatch id (stable across requeues, unlike the nonce).
    jobs: HashMap<u64, Job>,
    /// Nonce → dispatch id, for result posts.
    by_nonce: HashMap<String, u64>,
    next_id: u64,
    /// Owners by TENURE: an unguessable id the server mints when it makes a
    /// runner the owner of a key, and that the runner presents to renew its
    /// lease and to poll. It names one ownership, not one job, so it survives
    /// from job to job while the job nonce does not.
    owners: HashMap<String, Owner>,
    /// Key → tenure. A key has at most one owner.
    by_key: HashMap<String, String>,
    /// Jobs whose runner gave the key up while they ran: tenure → the job, and
    /// until when it may go on without a word from that runner ([`give_up`]).
    /// An entry outlives its job until the next [`sweep`].
    given_up: HashMap<String, (u64, Instant)>,
    /// Jobs in flight whose runner says that it is still there, by nonce
    /// ([`watch`]).
    watched: HashMap<String, Watch>,
    /// Nonces of cancelled jobs whose runner has not reported yet, and since
    /// when: [`lease`] tells it to stop.
    cancelled: HashMap<String, Instant>,
    /// How long an owner must have been idle before a waiting job may evict
    /// it ([`evict_after_idle`] in the server; zero in a `State::default()`,
    /// which unit tests use to evict at once).
    evict_after_idle: Duration,
    /// [`OWNER_IDLE_MAX_VAR`].
    owner_idle_max: Option<Duration>,
    /// Dynamically observed `pool_oid("host://<profile>")` → `"host://<profile>"`.
    known_host_oids: HashMap<String, String>,
    /// Short 1-for-1 turnaround tokens `(pool, expires_at)` bridging 0.5–2.5s
    /// `preflight_cmd` / Tailscale re-poll gaps on idle expiry or result post.
    repoll_grace: Vec<(String, Instant)>,
    /// What each SecretReaderKey's jobs have used.
    usage: crate::usage::Ledger,
    /// The most jobs of one client that run at once (`CAOS_MAX_RUNNING_PER_KEY`).
    max_running: Option<usize>,
    /// The most jobs of one client that may wait before new requests are
    /// refused (`CAOS_MAX_WAITING_PER_KEY`).
    max_waiting: Option<usize>,
}

const REPOLL_GRACE: Duration = Duration::from_secs(10);
const MAX_REPOLL_GRACE_ENTRIES: usize = 256;
const DEFAULT_KNOWN_HOST_PROFILES: &[&str] = &[
    "host://darwin-arm64/xcode",
    "host://darwin-arm64/gui",
    "host://darwin-arm64/iphone-paired",
    "host://darwin-arm64/macbook",
    "host://ios-arm64/iphone",
];

fn builtin_host_oids() -> &'static HashMap<String, String> {
    static MAP: OnceLock<HashMap<String, String>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m = HashMap::new();
        for &profile in DEFAULT_KNOWN_HOST_PROFILES {
            m.insert(pool_oid(profile), profile.to_string());
        }
        if let Ok(extra) = std::env::var("CAOS_KNOWN_HOST_PROFILES") {
            for raw in extra.split(',') {
                let trimmed = raw.trim();
                if trimmed.starts_with(caos_eval::HOST_SCHEME) {
                    m.insert(pool_oid(trimmed), trimmed.to_string());
                }
            }
        }
        m
    })
}

fn lookup_host_profile(st: &State, base_oid: &str) -> Option<String> {
    st.known_host_oids
        .get(base_oid)
        .or_else(|| builtin_host_oids().get(base_oid))
        .cloned()
}

/// The job arg by which stock upstream CAOS selects a Mac pool: a blob naming
/// the profile without the `host://` scheme.
const REQUIRED_MAC_ARG: &str = "required-mac";

/// `pool_oid("<profile>")` → `"host://<profile>"`.
fn builtin_mac_oids() -> &'static HashMap<String, String> {
    static MAP: OnceLock<HashMap<String, String>> = OnceLock::new();
    MAP.get_or_init(|| {
        builtin_host_oids()
            .values()
            .map(String::as_str)
            .chain(["host://darwin-arm64/macos"])
            .filter_map(|pool| {
                let profile = pool.strip_prefix(caos_eval::HOST_SCHEME)?;
                Some((pool_oid(profile), pool.to_string()))
            })
            .collect()
    })
}

/// The pool a `required-mac` entry names, if its profile is known.
fn lookup_mac_pool(st: &State, required_or_args: &ArgTree) -> Option<String> {
    let oid = required_or_args.get(REQUIRED_MAC_ARG)?;
    builtin_mac_oids().get(oid).cloned().or_else(|| {
        st.known_host_oids
            .values()
            .find(|pool| {
                pool.strip_prefix(caos_eval::HOST_SCHEME)
                    .is_some_and(|profile| &pool_oid(profile) == oid)
            })
            .cloned()
    })
}

/// The pool of runners that are the worker themselves (`required-native-worker-image`).
/// They run no containers, so they must not count as free container slots.
const NATIVE_POOL: &str = "native";

fn classify_poll_pool(
    st: &State,
    required: &ArgTree,
    lineage: &[ArgTree],
    tenure: Option<&str>,
    nix_true_oid: &str,
) -> String {
    let is_nix = required
        .get(caos_world::REQUIRED_NIX_ARG)
        .is_some_and(|v| v == nix_true_oid)
        || lineage.iter().any(|anc| {
            anc.get(caos_world::REQUIRED_NIX_ARG)
                .is_some_and(|v| v == nix_true_oid)
        });
    if is_nix {
        return "linux-nix".to_string();
    }
    if required.contains_key(REQUIRED_MAC_ARG) {
        return lookup_mac_pool(st, required).unwrap_or_else(|| "host://unknown".to_string());
    }
    if lineage.is_empty() {
        if let Some(base_oid) = required.get("base") {
            if let Some(host_pool) = lookup_host_profile(st, base_oid) {
                return host_pool;
            }
            if required.len() == 1 && tenure.is_none() {
                return "host://unknown".to_string();
            }
            return NATIVE_POOL.to_string();
        }
    }
    "linux".to_string()
}

fn classify_job_pool(st: &State, job: &Job, nix_true_oid: &str) -> String {
    if job.image_ref.starts_with(caos_eval::HOST_SCHEME) {
        return job.image_ref.clone();
    }
    if job
        .arg_entries
        .get(caos_world::REQUIRED_NIX_ARG)
        .is_some_and(|v| v == nix_true_oid)
    {
        return "linux-nix".to_string();
    }
    if job.arg_entries.contains_key(REQUIRED_MAC_ARG) {
        return lookup_mac_pool(st, &job.arg_entries)
            .unwrap_or_else(|| "host://unknown".to_string());
    }
    if is_native_base(&job.image_ref) || valid_native_image(&job.image_ref) {
        return NATIVE_POOL.to_string();
    }
    "linux".to_string()
}

fn pool_platform(pool: &str) -> &'static str {
    if pool.starts_with("host://ios-") || pool.ends_with("/iphone-paired") {
        "iphone"
    } else if pool.starts_with("host://darwin-") {
        "macos"
    } else {
        "linux"
    }
}

fn push_repoll_grace(st: &mut State, pool: String, now: Instant) {
    st.repoll_grace.retain(|(_, exp)| *exp > now);
    if st.repoll_grace.len() < MAX_REPOLL_GRACE_ENTRIES {
        st.repoll_grace.push((pool, now + REPOLL_GRACE));
    }
}

fn consume_repoll_grace(st: &mut State, pool: &str, now: Instant) {
    st.repoll_grace.retain(|(_, exp)| *exp > now);
    if let Some(pos) = st.repoll_grace.iter().position(|(p, _)| p == pool) {
        st.repoll_grace.swap_remove(pos);
    }
}

fn pools_from_state(st: &State, now: Instant) -> serde_json::Value {
    #[derive(Default)]
    struct Counts {
        idle: usize,
        busy: usize,
        queued: usize,
        /// `queued`, split by priority band ([`PRIORITY_BANDS`] order).
        queued_by_band: [usize; 3],
    }
    impl Counts {
        fn queue(&mut self, job: &Job) {
            self.queued += 1;
            self.queued_by_band[priority_band(job.priority)] += 1;
        }
    }
    let nix_true_oid = pool_oid(caos_world::REQUIRED_NIX_VALUE);
    let mut map: BTreeMap<String, Counts> = BTreeMap::new();

    for p in &st.parked {
        let pool = classify_poll_pool(
            st,
            &p.required,
            &p.lineage,
            p.tenure.as_deref(),
            &nix_true_oid,
        );
        map.entry(pool).or_default().idle += 1;
    }
    for (pool, exp) in &st.repoll_grace {
        if *exp > now {
            map.entry(pool.clone()).or_default().idle += 1;
        }
    }
    for job in st.jobs.values() {
        let pool = classify_job_pool(st, job, &nix_true_oid);
        match job.phase {
            Phase::Inflight => map.entry(pool).or_default().busy += 1,
            Phase::Queued => map.entry(pool).or_default().queue(job),
            Phase::Pending { deadline, .. } if deadline > now => {
                map.entry(pool).or_default().queue(job);
            }
            Phase::Pending { .. } => {}
        }
    }

    let mut ordered_keys: Vec<String> = map
        .iter()
        .filter(|(_, c)| c.idle > 0 || c.busy > 0 || c.queued > 0)
        .map(|(k, _)| k.clone())
        .collect();
    ordered_keys.sort_by(|a, b| {
        let rank = |s: &str| match s {
            "linux" => 0,
            "linux-nix" => 1,
            _ => 2,
        };
        (rank(a), a).cmp(&(rank(b), b))
    });

    let pools: Vec<serde_json::Value> = ordered_keys
        .into_iter()
        .map(|pool| {
            let c = &map[&pool];
            serde_json::json!({
                "pool": pool,
                "platform": pool_platform(&pool),
                "idle_slots": c.idle,
                "busy_slots": c.busy,
                "queued_jobs": c.queued,
                "queued_by_priority": {
                    PRIORITY_BANDS[0]: c.queued_by_band[0],
                    PRIORITY_BANDS[1]: c.queued_by_band[1],
                    PRIORITY_BANDS[2]: c.queued_by_band[2],
                },
                "total_slots": c.idle + c.busy,
            })
        })
        .collect();
    serde_json::json!({ "pools": pools })
}

/// `GET /runner/pools`: authenticated per-pool live capacity & queue counts.
pub(crate) fn pools(authorization: Option<&str>) -> Result<String, HttpError> {
    check_auth(authorization)?;
    let st = lock();
    Ok(pools_from_state(&st, Instant::now()).to_string())
}

/// The key of a keyed job: its image and its `affinity`, by oid. `None` for
/// every job that names no instance.
fn job_key(arg_entries: &ArgTree) -> Option<String> {
    let affinity = arg_entries.get(caos_world::AFFINITY_ARG)?;
    let base = arg_entries.get("base").map(String::as_str).unwrap_or("");
    Some(match arg_entries.get(NATIVE_IDENTITY_ARG) {
        Some(identity) => format!("{base}/{affinity}/{identity}"),
        None => format!("{base}/{affinity}"),
    })
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(State {
            evict_after_idle: evict_after_idle(),
            max_running: limit_from_env(MAX_RUNNING_VAR).expect("checked at startup"),
            max_waiting: limit_from_env(MAX_WAITING_VAR).expect("checked at startup"),
            owner_idle_max: limit_from_env(OWNER_IDLE_MAX_VAR)
                .expect("checked at startup")
                .map(|secs| Duration::from_secs(secs as u64)),
            ..State::default()
        })
    })
}

fn lock() -> std::sync::MutexGuard<'static, State> {
    state().lock().unwrap_or_else(|p| p.into_inner())
}

/// How long a job waited for a runner each time one took it, and how long the
/// runner then held it before posting a result or a failure. A job a runner
/// hands back waits again, so it is in the first once per hand-off; one that
/// never gets a result (handed back, or its owner's lease lapsed) is not in
/// the second.
static QUEUE_SECONDS: ByProbe = ByProbe::new();
static RUN_SECONDS: ByProbe = ByProbe::new();

/// The generic pool's slots, busy and idle: what the runner-prod hosts scale on.
/// A slot that names no pool is either running a job or parked on a poll
/// (runnerd's own, or a warm or resident container's between jobs), so the two
/// together are the pool's size wherever its slots are. A poll belongs to the
/// pool of its outermost runner, and a job to the pool it names; one that names
/// a pool runs elsewhere and is left out of both. So is what only a host or a
/// native runner takes, which names its pool by its image.
fn generic_slots(st: &State) -> (usize, usize) {
    let names_no_pool = |set: &ArgTree| {
        !set.keys()
            .any(|name| name.starts_with(caos_world::REQUIRED_ARG_PREFIX))
    };
    let nix_true_oid = pool_oid(caos_world::REQUIRED_NIX_VALUE);
    let busy = st
        .jobs
        .values()
        .filter(|job| {
            matches!(job.phase, Phase::Inflight)
                && names_no_pool(&job.arg_entries)
                && classify_job_pool(st, job, &nix_true_oid) == "linux"
        })
        .count();
    let idle = st
        .parked
        .iter()
        .filter(|p| {
            names_no_pool(p.lineage.first().unwrap_or(&p.required))
                && classify_poll_pool(
                    st,
                    &p.required,
                    &p.lineage,
                    p.tenure.as_deref(),
                    &nix_true_oid,
                ) == "linux"
        })
        .count();
    (busy, idle)
}

/// `GET /metrics`: the rendezvous state in Prometheus text format, for the
/// host's Datadog agent to scrape. Counts only, nothing about what a job is.
/// The server never counts workers (design/runner-protocol.md), so this is
/// jobs by phase and the parked polls, which are the idle capacity.
pub(crate) fn metrics() -> String {
    let st = lock();
    // Jobs by (phase, priority band): pending, queued, inflight x high, normal, low.
    let mut counts = [[0usize; 3]; 3];
    for job in st.jobs.values() {
        let phase = match job.phase {
            Phase::Pending { .. } => 0,
            Phase::Queued => 1,
            Phase::Inflight => 2,
        };
        counts[phase][priority_band(job.priority)] += 1;
    }
    let mut text = String::from(
        "# HELP caos_runner_jobs Dispatched jobs by phase and priority band: pending (no runner wants it yet), queued (waiting for a busy key owner), inflight (handed to a runner); priority is high (>0), normal (0) or low (<0).\n\
         # TYPE caos_runner_jobs gauge\n",
    );
    for (phase, name) in ["pending", "queued", "inflight"].iter().enumerate() {
        for (band, band_name) in PRIORITY_BANDS.iter().enumerate() {
            text.push_str(&format!(
                "caos_runner_jobs{{phase=\"{name}\",priority=\"{band_name}\"}} {}\n",
                counts[phase][band]
            ));
        }
    }
    let (busy, idle) = generic_slots(&st);
    text + &format!(
        "# HELP caos_runner_parked_polls Runner polls parked on the server: idle capacity.\n\
         # TYPE caos_runner_parked_polls gauge\n\
         caos_runner_parked_polls {}\n\
         # HELP caos_runner_generic_slots Slots of the generic pool (no required-* pool, no host or native work): busy (running a job) or idle (parked on a poll).\n\
         # TYPE caos_runner_generic_slots gauge\n\
         caos_runner_generic_slots{{state=\"busy\"}} {busy}\n\
         caos_runner_generic_slots{{state=\"idle\"}} {idle}\n",
        st.parked.len()
    ) + &QUEUE_SECONDS.render(
        "caos_job_queue_seconds",
        "How long a job waited for a runner, each time one took it.",
    ) + &RUN_SECONDS.render(
        "caos_job_run_seconds",
        "How long a runner held a job before posting its result or failure.",
    )
}

/// The configured runner token, if any.
fn token() -> Option<String> {
    std::env::var(TOKEN_ENV).ok().filter(|t| !t.is_empty())
}

/// Require the shared bearer token when one is configured.
fn check_auth(authorization: Option<&str>) -> Result<(), HttpError> {
    let Some(expected) = token() else {
        return Ok(());
    };
    match authorization.and_then(|h| h.strip_prefix("Bearer ")) {
        Some(got) if got == expected => Ok(()),
        _ => Err(HttpError::new(401, "missing or bad runner token")),
    }
}

/// A fresh nonce: unpredictable enough to be unguessable rendezvous state, and
/// unique across requeues and restarts.
fn new_nonce(id: u64) -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let seed = format!("{id}:{}:{}", std::process::id(), now.as_nanos());
    let digest = Sha256::digest(seed.as_bytes());
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// The git blob oid of a name — what a native identity arg's entry is. Memoized
/// per name: the set is tiny and this is read under the dispatch path.
pub(crate) fn pool_oid(name: &str) -> String {
    static MEMO: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let memo = MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(known) = memo.lock().expect("pool oid memo").get(name) {
        return known.clone();
    }
    let oid = gix::objs::compute_hash(
        gix::hash::Kind::Sha1,
        gix::objs::Kind::Blob,
        name.as_bytes(),
    )
    .expect("hashing a name")
    .to_string();
    memo.lock()
        .expect("pool oid memo")
        .insert(name.to_string(), oid.clone());
    oid
}

/// Does `required` match a job with `arg_entries`? The rendezvous is SYMMETRIC,
/// and both halves are pure oid equality:
///
/// * every (name, oid) the RUNNER requires must equal the job's entry of that
///   name — the runner saying which jobs it will accept;
/// * every job entry named with [`caos_world::REQUIRED_ARG_PREFIX`] must equal
///   the runner's required entry of that name — the JOB saying which runners it
///   will accept.
///
/// The second half is what makes a dedicated pool possible. The generic pool
/// requires nothing, so the first half alone matches it against everything,
/// including work that wanted a specific pool; a `required*` arg excludes it,
/// because it advertises no entry of that name. Nothing here knows what any
/// particular pool is FOR — a pool is just a name both sides
/// happen to agree on.
///
/// A job whose pool is absent therefore matches nothing and fails at its
/// pending deadline. That is the intended failure: leaking onto the general
/// pool is precisely what it asked not to do.
fn matches(required: &ArgTree, arg_entries: &ArgTree) -> bool {
    required
        .iter()
        .all(|(name, oid)| arg_entries.get(name) == Some(oid))
        && arg_entries
            .iter()
            .filter(|(name, _)| name.starts_with(caos_world::REQUIRED_ARG_PREFIX))
            .all(|(name, oid)| required.get(name) == Some(oid))
}

/// The job payload a matched poll is answered with.
fn payload(job: &Job) -> String {
    let mut body = serde_json::json!({
        // `req` is the wire field name; its value is the ArgTree hash.
        "req": job.arg_tree,
        "nonce": job.nonce,
        "image_ref": job.image_ref,
        // No execution deadline (see Phase::Inflight); 0 kept for payload
        // shape compatibility.
        "deadline_ms": 0,
    });
    if let Some(token) = token() {
        body["token"] = serde_json::Value::String(token);
    }
    if let Some(tenure) = &job.tenure {
        // Present on a keyed job only. A runner that sees one renews the lease
        // on it for as long as it holds it, and a resident worker's `caos next`
        // polls on it.
        body["tenure"] = serde_json::Value::String(tenure.clone());
    }
    if !job.secrets.is_empty() {
        // Out-of-band injection channel: the values reach only this worker, for
        // this job, and are never part of the ArgTree/cache key.
        body["secrets"] = serde_json::Value::Object(
            job.secrets
                .iter()
                .map(|(name, value)| (name.clone(), serde_json::Value::String(value.clone())))
                .collect(),
        );
    }
    body.to_string()
}

/// What a request says about itself rather than about the work: neither is in
/// the ArgTree or the cache key.
#[derive(Clone, Debug, Default)]
pub(crate) struct RequestMeta {
    /// The request comes from a prober, so its times are kept apart.
    pub(crate) probe: bool,
    /// Scheduling priority, already in range ([`clamp_priority`]).
    pub(crate) priority: i32,
    /// The digests of the SecretReaderKeys it presented (`mod usage`).
    pub(crate) reader_digests: Vec<String>,
    /// The keys the job counts against (`secrets::Context::clients`).
    pub(crate) clients: Vec<String>,
    /// The request's place among those that wait, until it has its first job.
    pub(crate) admission: Option<Arc<Admission>>,
    /// The started call the job is a part of (`mod cancel`).
    pub(crate) call: Option<Arc<Call>>,
}

/// A deduped request joined the run of `arg_tree`: every live job for it takes
/// the max of its priority and `priority`. Every choice among waiting jobs reads
/// the priority when it chooses, so the raise takes effect at once. A claimed
/// job is never preempted.
pub(crate) fn raise_priority(arg_tree: &str, priority: i32) {
    raise_jobs(&mut lock(), arg_tree, priority);
}

fn raise_jobs(st: &mut State, arg_tree: &str, priority: i32) {
    for job in st.jobs.values_mut().filter(|job| job.arg_tree == arg_tree) {
        job.priority = job.priority.max(priority);
    }
}

/// Whether generic runners may take a job: never for host work, whether it is
/// named by a `host://` image or by a `required-mac` arg.
fn allows_generic(image_ref: &str, arg_entries: &ArgTree) -> bool {
    !(image_ref.starts_with(caos_eval::HOST_SCHEME) || arg_entries.contains_key(REQUIRED_MAC_ARG))
}

/// The job reached its pending deadline unclaimed: 429 when its own client's
/// limit held it back, 503 when no runner came.
fn pending_deadline_error(st: &State, job: &Job) -> HttpError {
    if held(st, job) {
        return HttpError::new(
            429,
            format!(
                "busy: arg_tree {} waited {:?} because the SecretReaderKey that started it already runs as many \
                 jobs as it may (CAOS_MAX_RUNNING_PER_KEY)",
                job.arg_tree,
                pending_timeout()
            ),
        );
    }
    let host_detail = if job.allow_generic {
        String::new()
    } else {
        let nix_true_oid = pool_oid(caos_world::REQUIRED_NIX_VALUE);
        format!(
            ": no host runner registered for {}",
            classify_job_pool(st, job, &nix_true_oid)
        )
    };
    HttpError::new(
        503,
        format!(
            "no runner for arg_tree {} (waited {:?}){host_detail}; {}",
            job.arg_tree,
            pending_timeout(),
            start_note(job)
        ),
    )
}

/// Whether a job that no runner took can be sent again without repeating anything.
/// One that a runner took first may have been put back before or after its start.
fn start_note(job: &Job) -> &'static str {
    if job.started {
        "a runner took the job before and put it back"
    } else {
        "the job never started"
    }
}

/// 503: a host job's pool stayed empty for `grace`.
fn empty_host_pool_error(st: &State, job: &Job, grace: Duration) -> HttpError {
    let nix_true_oid = pool_oid(caos_world::REQUIRED_NIX_VALUE);
    HttpError::new(
        503,
        format!(
            "no runner for arg_tree {} (empty host pool for {grace:?}): no host runner registered for {}; {}",
            job.arg_tree,
            classify_job_pool(st, job, &nix_true_oid),
            start_note(job)
        ),
    )
}

/// 504: a host job's runner vanished while holding it.
fn host_runner_lost_error(st: &State, job: &Job) -> HttpError {
    let nix_true_oid = pool_oid(caos_world::REQUIRED_NIX_VALUE);
    HttpError::new(
        504,
        format!(
            "host runner lost while running arg_tree {} on {} (exceeded {:?})",
            job.arg_tree,
            classify_job_pool(st, job, &nix_true_oid),
            host_inflight_timeout()
        ),
    )
}

/// Run ArgTree `arg_tree` (its top level `arg_entries`, resolved image
/// `image_ref`) through the runner rendezvous, blocking until a runner posts its
/// result.
pub(crate) fn dispatch(
    arg_tree: &str,
    arg_entries: ArgTree,
    image_ref: &str,
    secrets: Vec<(String, String)>,
    request: RequestMeta,
    mut start_sub_run: impl FnMut(&str) -> Result<(), HttpError>,
    mut on_note: impl FnMut(Note),
) -> Result<String, HttpError> {
    let allow_generic = allows_generic(image_ref, &arg_entries);
    let (event_tx, event_rx) = mpsc::channel();
    let id = {
        let mut st = lock();
        // Under the lock that [`cancel`] holds, so no job of the call slips by it.
        if request.call.as_ref().is_some_and(|c| c.is_cancelled()) {
            return Err(cancelled_error());
        }
        if image_ref.starts_with(caos_eval::HOST_SCHEME) {
            st.known_host_oids
                .insert(pool_oid(image_ref), image_ref.to_string());
        }
        let id = st.next_id;
        st.next_id += 1;
        let nonce = new_nonce(id);
        st.by_nonce.insert(nonce.clone(), id);
        let deadline = Instant::now() + pending_timeout();
        let key = job_key(&arg_entries);
        st.jobs.insert(
            id,
            Job {
                arg_tree: arg_tree.to_string(),
                image_ref: image_ref.to_string(),
                arg_entries,
                allow_generic,
                secrets,
                nonce,
                phase: Phase::Pending {
                    deadline,
                    defer_generic_until: None,
                },
                enqueued: Instant::now(),
                priority: request.priority,
                clients: request.clients,
                since: Instant::now(),
                probe: request.probe,
                reader_digests: request.reader_digests,
                started: false,
                events: event_tx,
                key,
                tenure: None,
                kicked: false,
                machine: None,
                call: request.call,
            },
        );
        // From here on the job itself is counted.
        if let Some(admission) = &request.admission {
            admission.release();
        }
        offer_job(&mut st, id);
        id
    };

    loop {
        // Sleep until the job's current phase deadline (the result sender wakes
        // us early through the channel).
        let wait = {
            let st = lock();
            match st.jobs.get(&id).map(|j| &j.phase) {
                Some(Phase::Pending { deadline, .. }) => {
                    let job = &st.jobs[&id];
                    let rem = deadline.saturating_duration_since(Instant::now());
                    let empty_grace = empty_host_pool_timeout();
                    if !job.allow_generic && !empty_grace.is_zero() {
                        rem.min(empty_grace)
                    } else {
                        rem
                    }
                }
                Some(Phase::Inflight) => {
                    let job = &st.jobs[&id];
                    if !job.allow_generic && job.tenure.is_none() {
                        (job.since + host_inflight_timeout())
                            .saturating_duration_since(Instant::now())
                    } else {
                        Duration::from_secs(3600)
                    }
                }
                // Claimed / queued container job: runs until its result arrives.
                Some(Phase::Queued) => Duration::from_secs(3600),
                // Job already resolved and removed: the outcome is in the channel.
                None => Duration::ZERO,
            }
        };
        match event_rx.recv_timeout(wait.max(Duration::from_millis(10))) {
            Ok(DispatchEvent::Note(note)) => on_note(note),
            Ok(DispatchEvent::Outcome(Outcome::Done(result))) => return Ok(result),
            Ok(DispatchEvent::Outcome(Outcome::Failed(message))) => {
                return Err(HttpError::new(500, message))
            }
            Ok(DispatchEvent::Outcome(Outcome::Cancelled)) => return Err(cancelled_error()),
            Ok(DispatchEvent::SubRun { arg_tree, reply }) => {
                let outcome = start_sub_run(&arg_tree)
                    .map_err(|error| (error.status(), error.message().to_string()));
                let _ = reply.send(outcome);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut st = lock();
                let Some(job) = st.jobs.get(&id) else {
                    // Resolved between the timeout and the lock; loop to drain
                    // the channel (the sender removed the job before sending).
                    continue;
                };
                let now = Instant::now();
                let empty_grace = empty_host_pool_timeout();
                match job.phase {
                    Phase::Pending { deadline, .. } if now >= deadline => {
                        let job = remove_job(&mut st, id);
                        return Err(pending_deadline_error(&st, &job));
                    }
                    Phase::Pending { .. }
                        if empty_host_pool_expired(&st, job, now, empty_grace) =>
                    {
                        let job = remove_job(&mut st, id);
                        return Err(empty_host_pool_error(&st, &job, empty_grace));
                    }
                    Phase::Inflight
                        if host_job_inflight_expired(job, now, host_inflight_timeout()) =>
                    {
                        let job = remove_job(&mut st, id);
                        offer_held(&mut st, &job.clients);
                        return Err(host_runner_lost_error(&st, &job));
                    }
                    // Deadline moved (claimed or requeued meanwhile): re-wait.
                    Phase::Pending { .. } | Phase::Queued | Phase::Inflight => {}
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(HttpError::new(500, "runner rendezvous lost the job"));
            }
        }
    }
}

/// `POST /sub-run` — ask the compute thread that owns an in-flight job to
/// start one exact child request. The nonce is the entire authority: it is
/// unpredictable, scoped to one claimed job, and removed with that job.
pub(crate) fn sub_run(body: &str) -> Result<Vec<u8>, HttpError> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|error| HttpError::new(400, format!("invalid sub-run json: {error}")))?;
    let arg_tree = value["req"].as_str().unwrap_or_default();
    let nonce = value["nonce"].as_str().unwrap_or_default();
    if !valid_hex(arg_tree, 40) {
        return Err(HttpError::new(
            400,
            "sub-run needs a lowercase request hash",
        ));
    }
    if !valid_hex(nonce, 32) {
        return Err(HttpError::new(400, "sub-run needs a lowercase job nonce"));
    }

    let events = {
        let st = lock();
        let Some(id) = st.by_nonce.get(nonce) else {
            return Err(HttpError::new(410, "unknown or consumed job nonce"));
        };
        let job = &st.jobs[id];
        if !matches!(job.phase, Phase::Inflight) {
            return Err(HttpError::new(409, "job is not in flight"));
        }
        job.events.clone()
    };
    let (reply_tx, reply_rx) = mpsc::channel();
    events
        .send(DispatchEvent::SubRun {
            arg_tree: arg_tree.to_string(),
            reply: reply_tx,
        })
        .map_err(|_| HttpError::new(410, "job finished before sub-run admission"))?;
    match reply_rx.recv() {
        Ok(Ok(())) => Ok(b"{}".to_vec()),
        Ok(Err((status, message))) => Err(HttpError::new(status, message)),
        Err(_) => Err(HttpError::new(410, "job finished before sub-run admission")),
    }
}

/// `POST /trace/child` — record that the CALLING job dispatched `req` under
/// `name`, so a reader following the caller's record descends into it.
///
/// This exists for work a job starts on ANOTHER STACK. The dev stack a test run
/// brings up writes its trace records to the same redis (`stack/serve` points
/// it at the host's, and `caos:trace:<argtree>` carries no cache namespace), so
/// the records are already side by side — what was missing was the one edge
/// joining them. With it, `status` on the outer job renders the whole suite.
///
/// The nonce is the entire authority, exactly as for `/sub-run`: it names one
/// claimed job, it is unpredictable, and it dies with the job. A caller can
/// only ever add an edge under ITSELF.
pub(crate) fn trace_child(config: &crate::Config, body: &str) -> Result<Vec<u8>, HttpError> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|error| HttpError::new(400, format!("invalid trace-child json: {error}")))?;
    let child = value["req"].as_str().unwrap_or_default();
    let nonce = value["nonce"].as_str().unwrap_or_default();
    let name = value["name"].as_str().unwrap_or_default();
    if !valid_hex(child, 40) {
        return Err(HttpError::new(
            400,
            "trace-child needs a lowercase request hash",
        ));
    }
    if !valid_hex(nonce, 32) {
        return Err(HttpError::new(
            400,
            "trace-child needs a lowercase job nonce",
        ));
    }
    if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_ascii_graphic()) {
        return Err(HttpError::new(
            400,
            "trace-child needs a short printable name",
        ));
    }

    let parent = {
        let st = lock();
        let Some(id) = st.by_nonce.get(nonce) else {
            return Err(HttpError::new(410, "unknown or consumed job nonce"));
        };
        let job = &st.jobs[id];
        if !matches!(job.phase, Phase::Inflight) {
            return Err(HttpError::new(409, "job is not in flight"));
        }
        job.arg_tree.clone()
    };
    crate::status::child(config, &parent, "stack", name, child);
    Ok(b"{}".to_vec())
}

/// `POST /trace/phase` — the CALLING job says what it is doing now
/// (`{"nonce", "name"}`), or with no `name` that its last phase is over
/// ([`crate::status::phase`]). The nonce is the authority, as for
/// `/trace/child`: a caller marks phases only under itself.
pub(crate) fn trace_phase(config: &crate::Config, body: &str) -> Result<Vec<u8>, HttpError> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|error| HttpError::new(400, format!("invalid trace-phase json: {error}")))?;
    let nonce = value["nonce"].as_str().unwrap_or_default();
    let name = value["name"].as_str();
    if !valid_hex(nonce, 32) {
        return Err(HttpError::new(
            400,
            "trace-phase needs a lowercase job nonce",
        ));
    }
    if name.is_some_and(|name| {
        name.is_empty()
            || name.len() > 64
            || !name.chars().all(|c| c.is_ascii_graphic() || c == ' ')
    }) {
        return Err(HttpError::new(
            400,
            "trace-phase needs a short printable name",
        ));
    }
    let parent = {
        let st = lock();
        let Some(id) = st.by_nonce.get(nonce) else {
            return Err(HttpError::new(410, "unknown or consumed job nonce"));
        };
        st.jobs[id].arg_tree.clone()
    };
    crate::status::phase(config, &parent, name);
    Ok(b"{}".to_vec())
}

fn valid_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// Remove job `id` (and its nonce mapping), returning it.
fn remove_job(st: &mut State, id: u64) -> Job {
    let job = st.jobs.remove(&id).expect("job present under lock");
    st.by_nonce.remove(&job.nonce);
    count_run_time(&mut st.usage, &job);
    job
}

/// A job is leaving the runner that holds it, if one does: count the time it
/// had there for the job's keys. Every way out of [`Phase::Inflight`] calls it.
fn count_run_time(usage: &mut crate::usage::Ledger, job: &Job) {
    if matches!(job.phase, Phase::Inflight) {
        usage.ran(&job.reader_digests, job.since.elapsed());
    }
}

/// What the keys with these digests have used, for `GET /usage`.
pub(crate) fn usage(digests: &[String]) -> serde_json::Value {
    usage_of(&lock(), digests)
}

fn usage_of(st: &State, digests: &[String]) -> serde_json::Value {
    let live = st.jobs.values().map(|job| {
        let live = match job.phase {
            Phase::Inflight => crate::usage::Live::Running(job.since.elapsed()),
            Phase::Pending { .. } | Phase::Queued => crate::usage::Live::Waiting,
        };
        (job.reader_digests.as_slice(), live)
    });
    st.usage.report(digests, live)
}

/// How long the runner of a cancelled job is told to stop it. Far longer than one
/// that cannot reach the server keeps a job (90 s).
const CANCELLED_KEPT: Duration = Duration::from_secs(60 * 60);

/// End `call` for a caller with the keys `clients`: its waiting jobs go, and the
/// runners of its running ones are told to stop when they next renew.
pub(crate) fn cancel(call: &Arc<Call>, clients: &[String]) -> CancelOutcome {
    cancel_in(&mut lock(), call, clients, Instant::now())
}

fn cancel_in(st: &mut State, call: &Arc<Call>, clients: &[String], now: Instant) -> CancelOutcome {
    let ids: Vec<u64> = st
        .jobs
        .iter()
        .filter(|(_, job)| same_call(job.call.as_ref(), Some(call)))
        .map(|(id, _)| *id)
        .collect();
    let obstacle = ids.iter().find_map(|id| obstacle(st, &st.jobs[id]));
    let outcome = call.cancel(clients, obstacle);
    if outcome != CancelOutcome::Cancelled {
        return outcome;
    }
    st.cancelled
        .retain(|_, since| now.duration_since(*since) < CANCELLED_KEPT);
    let jobs: Vec<Job> = ids.iter().map(|id| remove_job(st, *id)).collect();
    for owner in st.owners.values_mut() {
        owner.queue.retain(|id| !ids.contains(id));
    }
    for job in jobs {
        eprintln!("caos-server: job {} cancelled by its caller", job.arg_tree);
        if matches!(job.phase, Phase::Inflight) {
            st.cancelled.insert(job.nonce, now);
        }
        offer_held(st, &job.clients);
        let _ = job.events.send(DispatchEvent::Outcome(Outcome::Cancelled));
    }
    outcome
}

/// What keeps `job` from being cancelled.
fn obstacle(st: &State, job: &Job) -> Option<CancelOutcome> {
    if !job.allow_generic || valid_native_image(&job.image_ref) {
        return Some(CancelOutcome::HostJob);
    }
    match job.phase {
        Phase::Pending { .. } | Phase::Queued => None,
        Phase::Inflight if job.tenure.is_some() => Some(CancelOutcome::Instance),
        Phase::Inflight if !st.watched.contains_key(&job.nonce) => {
            Some(CancelOutcome::RunnerNotListening)
        }
        Phase::Inflight => None,
    }
}

/// 410 to a runner whose nonce names no job of its own (any more).
fn gone(st: &State, nonce: &str) -> HttpError {
    let why = match st.cancelled.contains_key(nonce) {
        true => caos_world::JOB_CANCELLED,
        false => "unknown or consumed nonce",
    };
    HttpError::new(410, why)
}

/// Put job `id` back in Pending under a fresh nonce (result-deadline miss, or
/// an explicit requeue verb), then offer it to the parked polls again.
fn requeue(st: &mut State, id: u64, defer_generic: Option<Duration>) {
    let nonce = new_nonce(id);
    let old = {
        let job = st.jobs.get_mut(&id).expect("job present under lock");
        count_run_time(&mut st.usage, job);
        let old = std::mem::replace(&mut job.nonce, nonce.clone());
        job.since = Instant::now();
        job.phase = Phase::Pending {
            deadline: Instant::now() + pending_timeout(),
            defer_generic_until: defer_generic.map(|d| Instant::now() + d),
        };
        old
    };
    st.by_nonce.remove(&old);
    st.by_nonce.insert(nonce, id);
    offer_job(st, id);
    let clients = st.jobs[&id].clients.clone();
    offer_held(st, &clients);
}

/// Admitted requests that have no job yet, by key. A lock of its own, taken
/// last, so that an [`Admission`] can be dropped while the state is locked.
static PREPARING: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

fn preparing() -> std::sync::MutexGuard<'static, BTreeMap<String, usize>> {
    PREPARING.lock().unwrap_or_else(|p| p.into_inner())
}

/// An admitted request's place among those that wait. A request has no job
/// until its expression is evaluated and its image resolved, and `/start`
/// answers before that, so without this a caller could send any number of
/// requests before the first one counts. Given back when the request's first
/// job is dispatched, or when the request ends without one.
#[derive(Debug)]
pub(crate) struct Admission {
    clients: Vec<String>,
    open: AtomicBool,
}

impl Admission {
    fn release(&self) {
        if !self.open.swap(false, Ordering::Relaxed) {
            return;
        }
        let mut preparing = preparing();
        for client in &self.clients {
            if let Some(count) = preparing.get_mut(client) {
                *count -= 1;
                if *count == 0 {
                    preparing.remove(client);
                }
            }
        }
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.release();
    }
}

/// Refuse a request for work with 429 while one of its keys has `max_waiting`
/// jobs or requests waiting. Only for requests from outside: what a run in
/// progress starts goes through [`dispatch`] unasked, or work already begun
/// could not finish.
pub(crate) fn admit(clients: &[String]) -> Result<Option<Arc<Admission>>, HttpError> {
    admit_to(&lock(), clients)
}

fn admit_to(st: &State, clients: &[String]) -> Result<Option<Arc<Admission>>, HttpError> {
    let Some(max) = st.max_waiting.filter(|_| !clients.is_empty()) else {
        return Ok(None);
    };
    let mut preparing = preparing();
    for client in clients {
        let jobs = st
            .jobs
            .values()
            .filter(|job| job.clients.contains(client))
            .filter(|job| match job.phase {
                Phase::Pending { .. } | Phase::Queued => true,
                Phase::Inflight => false,
            })
            .count();
        let waiting = jobs + preparing.get(client).copied().unwrap_or(0);
        if waiting >= max {
            return Err(HttpError::new(
                429,
                format!(
                    "busy: {waiting} jobs of this SecretReaderKey are already waiting (the limit \
                     is {max}). Nothing was started. Try again later, with less work at once."
                ),
            ));
        }
    }
    for client in clients {
        *preparing.entry(client.clone()).or_default() += 1;
    }
    Ok(Some(Arc::new(Admission {
        clients: clients.to_vec(),
        open: AtomicBool::new(true),
    })))
}

/// The clients that run as many jobs as `max_running` lets them, for a scan
/// over many jobs; [`held`] asks about one.
fn full_clients(st: &State) -> HashSet<&str> {
    let Some(max) = st.max_running else {
        return HashSet::new();
    };
    let mut running: HashMap<&str, usize> = HashMap::new();
    for job in st.jobs.values() {
        if matches!(job.phase, Phase::Inflight) {
            for client in &job.clients {
                *running.entry(client).or_default() += 1;
            }
        }
    }
    running.retain(|_, count| *count >= max);
    running.into_keys().collect()
}

/// Whether `job` must wait although a runner may be free: one of its keys already
/// runs `max_running` jobs. Not asked for a job whose key has an owner, which
/// holds its slot either way.
fn held(st: &State, job: &Job) -> bool {
    held_by(&full_clients(st), job)
}

fn held_by(full: &HashSet<&str>, job: &Job) -> bool {
    job.clients.iter().any(|c| full.contains(c.as_str()))
}

/// A job of `clients` stopped running: give its place, under each of its keys,
/// to the next job that was held back. In dispatch order the first job that a
/// parked poll can take gets it; if none can, the first job that has not yet
/// had a runner evicted for it makes room as [`offer_job`] does.
fn offer_held(st: &mut State, clients: &[String]) {
    if st.max_running.is_none() {
        return;
    }
    for client in clients {
        if st.parked.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut waiting: Vec<_> = st
            .jobs
            .iter()
            .filter(|(_, job)| job.clients.contains(client))
            .filter(|(_, job)| matches!(job.phase, Phase::Pending { .. }))
            .map(|(&id, job)| (dispatch_order(job, now), id))
            .collect();
        waiting.sort();
        if waiting.iter().any(|&(_, id)| claim_parked(st, id)) {
            continue;
        }
        let full = full_clients(st);
        let next = waiting.iter().map(|&(_, id)| id).find(|id| {
            let job = &st.jobs[id];
            !job.kicked && !held_by(&full, job)
        });
        if let Some(id) = next {
            offer_job(st, id);
        }
    }
}

/// Try to hand pending job `id` to a parked poll ([`claim_parked`]). If nothing
/// matches, kick the deepest parked poll whose lineage could serve the job (its
/// exit lets an ancestor poll — the anti-starvation cascade). An owner goes only
/// when no other poll could, and of those the one idle longest: it loses what it
/// built up, and the one that has just worked is the one most likely to be asked
/// again.
fn offer_job(st: &mut State, id: u64) {
    // A keyed job whose key has an owner is the owner's, and goes to nobody
    // else: not to a warm runner, not to the generic pool, and not into the
    // eviction cascade below. Whether the owner is parked or busy is its own
    // business; the queue holds the job until it asks.
    if let Some(tenure) = st
        .jobs
        .get(&id)
        .and_then(|job| job.key.as_ref())
        .and_then(|key| st.by_key.get(key))
        .cloned()
    {
        enqueue_for_owner(st, id, &tenure);
        return;
    }
    // Neither handed out nor worth an eviction until one of its client's jobs
    // is done ([`offer_held`]).
    if claim_parked(st, id) || held(st, &st.jobs[&id]) {
        return;
    }
    let now = Instant::now();
    let (arg_entries, block_generic) = generic_block(&st.jobs[&id], now);
    let live = |p: &ParkedPoll| now < p.matchable_until;
    // No match: kick a poll whose lineage covers the job. One kick
    // per offer — the freed parent's poll either matches or is kicked in turn.
    // An owner idle for less than `evict_after_idle` is skipped: the sweep
    // evicts it for this job, if it is still waiting, once it has been idle
    // that long ([`evict_idle_owners`]).
    let kick = st
        .parked
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            live(p)
                && p.lineage
                    .iter()
                    .any(|l| !(block_generic && l.is_empty()) && matches(l, &arg_entries))
        })
        .filter(|(_, p)| p.tenure.as_ref().is_none_or(|t| evictable(st, t, now)))
        .max_by_key(|(_, p)| {
            let idle_since = p.tenure.as_ref().map(|t| idle_since(st, t));
            (std::cmp::Reverse(idle_since), p.required.len(), p.id)
        })
        .map(|(i, _)| i);
    if let Some(i) = kick {
        let poll = st.parked.remove(i);
        st.jobs.get_mut(&id).expect("job present under lock").kicked = true;
        // An evicted owner is released. Its queue is empty: a job for its key
        // is handed to a parked owner at once, so a parked owner never has one.
        if let Some(tenure) = &poll.tenure {
            log_line!(
                "caos-server: evicting parked owner {tenure} (key {}) for waiting job {}",
                owner_key(st, tenure),
                st.jobs[&id].arg_tree
            );
            release_owner(st, tenure);
        }
        let _ = poll.reply.send(PollReply::Exit);
    }
}

/// What decides whether a poll may take `job`: its entries, and whether generic
/// polls are out (never for host work, not yet after a deferring requeue).
fn generic_block(job: &Job, now: Instant) -> (ArgTree, bool) {
    let defer = match job.phase {
        Phase::Pending {
            defer_generic_until: Some(until),
            ..
        } => until > now,
        Phase::Pending { .. } | Phase::Queued | Phase::Inflight => false,
    };
    (job.arg_entries.clone(), !job.allow_generic || defer)
}

/// Hand pending job `id` to the parked poll that fits it best, if one fits and
/// the job is not [`held`]: the most specific, then the one whose machine has the
/// most processors free, then the newest. Returns whether it was handed out.
fn claim_parked(st: &mut State, id: u64) -> bool {
    if held(st, &st.jobs[&id]) {
        return false;
    }
    let now = Instant::now();
    let (arg_entries, block_generic) = generic_block(&st.jobs[&id], now);
    let best = st
        .parked
        .iter()
        .enumerate()
        .filter(|(_, p)| now < p.matchable_until && matches(&p.required, &arg_entries))
        .filter(|(_, p)| !(block_generic && p.required.is_empty()))
        .max_by_key(|(_, p)| (p.required.len(), free_processors(st, p, now), p.id))
        .map(|(i, _)| i);
    let Some(i) = best else {
        return false;
    };
    let poll = st.parked.remove(i);
    claim(st, id, &poll.reply, poll.machine.as_ref());
    true
}

/// Hand job `id` to a poll: mark it inflight and answer the poll. If the job is
/// keyed and its key has no owner yet, the poll's runner becomes the owner in
/// this same step, under the one lock that every offer takes — so two first
/// messages cannot both claim, and the second finds an owner and queues.
fn claim(st: &mut State, id: u64, reply: &mpsc::Sender<PollReply>, machine: Option<&Machine>) {
    let key = st.jobs.get(&id).and_then(|job| job.key.clone());
    if let Some(key) = key {
        if !st.by_key.contains_key(&key) {
            create_owner(st, id, key);
        }
    }
    let job = st.jobs.get_mut(&id).expect("job present under lock");
    job.phase = Phase::Inflight;
    job.machine = machine.map(|m| m.id.clone());
    QUEUE_SECONDS.observe(job.probe, job.since.elapsed());
    job.since = Instant::now();
    if !job.started {
        job.started = true;
        st.usage.started(&job.reader_digests);
    }
    let _ = job.events.send(DispatchEvent::Note(Note::Started));
    let body = payload(job);
    let _ = reply.send(PollReply::Job(body));
}

/// Make the runner that is taking job `id` the owner of `key`, and pull every
/// other pending job for the key into its queue. Jobs for the key that arrive
/// from now on queue through [`offer_job`].
///
/// The long first lease is for a container that has yet to start. A native runner
/// is the process that polled, so it gets the ordinary one: killed while parked, it
/// is still handed the job, and nobody would run anything for the key until the
/// lease lapsed.
fn create_owner(st: &mut State, id: u64, key: String) {
    let first_lease = match valid_native_image(&st.jobs[&id].image_ref) {
        true => lease_ttl(),
        false => lease_start_ttl(),
    };
    let tenure = new_nonce(st.next_id);
    st.next_id += 1;
    let now = Instant::now();
    let mut waiting: Vec<((std::cmp::Reverse<i64>, Instant), u64)> = st
        .jobs
        .iter()
        .filter(|(&other, job)| {
            other != id
                && job.key.as_deref() == Some(key.as_str())
                && matches!(job.phase, Phase::Pending { .. })
        })
        .map(|(&other, job)| (dispatch_order(job, now), other))
        .collect();
    waiting.sort();
    for (_, other) in &waiting {
        st.jobs
            .get_mut(other)
            .expect("job present under lock")
            .phase = Phase::Queued;
    }
    st.owners.insert(
        tenure.clone(),
        Owner {
            key: key.clone(),
            lease_until: Instant::now() + first_lease,
            renewed: false,
            queue: waiting.into_iter().map(|(_, other)| other).collect(),
            current: Some(id),
            parked: None,
            idle_since: None,
            evict_after_idle: None,
        },
    );
    st.by_key.insert(key, tenure.clone());
    st.jobs.get_mut(&id).expect("job present under lock").tenure = Some(tenure);
    spawn_sweeper();
}

/// Put keyed job `id` in `tenure`'s mailbox, and hand it over now if the owner
/// is waiting for work.
fn enqueue_for_owner(st: &mut State, id: u64, tenure: &str) {
    st.jobs.get_mut(&id).expect("job present under lock").phase = Phase::Queued;
    st.owners
        .get_mut(tenure)
        .expect("owner present under lock")
        .queue
        .push_back(id);
    drain_owner(st, tenure);
}

/// If `tenure`'s owner is parked and has work waiting, hand it the head of its
/// queue. A parked poll whose TTL is about to run out is left alone: it answers
/// `idle` and the owner's next poll takes the job, so the job is never handed to
/// a connection the runner is abandoning.
fn drain_owner(st: &mut State, tenure: &str) {
    let now = Instant::now();
    let Some(owner) = st.owners.get(tenure) else {
        return;
    };
    let (Some(poll_id), true) = (owner.parked, !owner.queue.is_empty()) else {
        return;
    };
    let Some(position) = st
        .parked
        .iter()
        .position(|p| p.id == poll_id && now < p.matchable_until)
    else {
        return;
    };
    let poll = st.parked.remove(position);
    let id = take_next(st, tenure).expect("queue checked non-empty");
    let owner = st.owners.get_mut(tenure).expect("owner present under lock");
    owner.parked = None;
    owner.current = Some(id);
    owner.idle_since = None;
    st.jobs.get_mut(&id).expect("job present under lock").tenure = Some(tenure.to_string());
    claim(st, id, &poll.reply, poll.machine.as_ref());
}

/// Take from `tenure`'s queue the job to hand out next, by [`dispatch_order`]:
/// the most urgent now, the oldest among equals. Every hand-out from an owner's
/// queue goes through here, whether the owner was parked or is polling.
fn take_next(st: &mut State, tenure: &str) -> Option<u64> {
    let now = Instant::now();
    let queue = &st.owners.get(tenure)?.queue;
    let (_, position) = queue
        .iter()
        .enumerate()
        .filter_map(|(position, id)| Some((dispatch_order(st.jobs.get(id)?, now), position)))
        .min()?;
    st.owners.get_mut(tenure)?.queue.remove(position)
}

/// [`settle_owner_idle`] for an image that declares no idle period.
#[cfg(test)]
fn settle_owner(st: &mut State, tenure: &str, keep: bool) {
    settle_owner_idle(st, tenure, keep, None);
}

/// The owner's job has finished. With `keep` the runner stays the owner and is
/// about to poll for its queue, and `idle` is its image's own idle period, if
/// it declares one (already cut to [`evict_after_idle_max`]); otherwise it is
/// done with the key.
fn settle_owner_idle(st: &mut State, tenure: &str, keep: bool, idle: Option<Duration>) {
    if keep {
        if let Some(owner) = st.owners.get_mut(tenure) {
            owner.current = None;
            owner.idle_since = Some(Instant::now());
            owner.evict_after_idle = idle;
        }
    } else {
        release_owner(st, tenure);
    }
}

/// The key `tenure` owns, for a log line: `<base>/<affinity>`, by oid, so an
/// eviction can be told apart by instance. `?` if the owner is already gone.
fn owner_key(st: &State, tenure: &str) -> String {
    st.owners
        .get(tenure)
        .map_or_else(|| "?".to_string(), |owner| owner.key.clone())
}

/// End an ownership without failing anything: the key is free, and every job
/// still queued for it goes back to the pending table (fresh deadline, unowned)
/// to be offered again. The job in flight, if there is one, is left to post its
/// own result.
fn release_owner(st: &mut State, tenure: &str) {
    let Some(owner) = st.owners.remove(tenure) else {
        return;
    };
    st.by_key.remove(&owner.key);
    if let Some(poll_id) = owner.parked {
        st.parked.retain(|p| p.id != poll_id);
    }
    // Offered most urgent first, so that one becomes the next owner's first
    // job and the rest queue behind it.
    let now = Instant::now();
    let mut queue: Vec<u64> = owner.queue.into();
    queue.sort_by_cached_key(|id| st.jobs.get(id).map(|job| dispatch_order(job, now)));
    for id in queue {
        if let Some(job) = st.jobs.get_mut(&id) {
            job.phase = Phase::Pending {
                deadline: Instant::now() + pending_timeout(),
                defer_generic_until: None,
            };
            job.tenure = None;
        }
        offer_job(st, id);
    }
}

/// An owner whose lease lapsed is presumed dead. Its job in flight FAILS — a
/// failure is never cached, so the caller can retry — and its queue returns to
/// the pool as for [`release_owner`].
fn lapse_owner(st: &mut State, tenure: &str) {
    let Some(current) = st.owners.get(tenure).and_then(|owner| owner.current) else {
        release_owner(st, tenure);
        return;
    };
    release_owner(st, tenure);
    if st.jobs.contains_key(&current) {
        fail_unheard(
            st,
            current,
            "the runner owning this job's instance stopped renewing its lease",
        );
    }
}

/// Fail a job in flight whose runner is presumed dead.
fn fail_unheard(st: &mut State, id: u64, why: &str) {
    let job = remove_job(st, id);
    offer_held(st, &job.clients);
    let retry = match job.tenure {
        Some(_) => "the instance is released, so a retry starts a new one",
        None => "a retry runs it again",
    };
    let _ = job
        .events
        .send(DispatchEvent::Outcome(Outcome::Failed(format!(
            "{why} (job {}); {retry}",
            job.arg_tree
        ))));
}

/// The runner gives its key up. Without an owner no lease watches the job it is
/// still running, if there is one, so that job gets a limit of its own: it fails
/// unless its runner reports, or renews ([`renew`]), within a lease's time.
fn give_up(st: &mut State, tenure: &str, now: Instant) {
    let current = st.owners.get(tenure).and_then(|owner| owner.current);
    release_owner(st, tenure);
    if let Some(id) = current {
        st.given_up
            .insert(tenure.to_string(), (id, now + lease_ttl()));
    }
}

/// The job that `tenure`'s runner still had when it gave the key up, if it is
/// still running there. A job that was requeued has another tenure or none.
fn given_up_job(st: &State, tenure: &str) -> Option<u64> {
    let (id, _) = st.given_up.get(tenure)?;
    let job = st.jobs.get(id)?;
    (job.tenure.as_deref() == Some(tenure)).then_some(*id)
}

/// A runner is heard from. Returns whether its tenure is still good for
/// something: it owns a key, or finishes a job after giving its key up.
fn renew(st: &mut State, tenure: &str, now: Instant) -> bool {
    let until = now + lease_ttl();
    if let Some(owner) = st.owners.get_mut(tenure) {
        owner.lease_until = until;
        owner.renewed = true;
        return true;
    }
    let Some(id) = given_up_job(st, tenure) else {
        return false;
    };
    st.given_up.insert(tenure.to_string(), (id, until));
    true
}

/// End every ownership whose lease has lapsed at `now`, and fail every job whose
/// runner gave its key up and has not been heard from since.
fn sweep(st: &mut State, now: Instant) {
    let lapsed: Vec<String> = st
        .owners
        .iter()
        .filter(|(_, owner)| owner.lease_until < now)
        .map(|(tenure, _)| tenure.clone())
        .collect();
    for tenure in lapsed {
        log_line!("caos-server: owner {tenure}'s lease lapsed; releasing its key");
        lapse_owner(st, &tenure);
    }
    let given_up: Vec<(String, Instant)> = st
        .given_up
        .iter()
        .map(|(tenure, (_, until))| (tenure.clone(), *until))
        .collect();
    for (tenure, until) in given_up {
        let running = given_up_job(st, &tenure);
        if running.is_some() && until >= now {
            continue;
        }
        st.given_up.remove(&tenure);
        if let Some(id) = running {
            log_line!(
                "caos-server: no word from {tenure} since it gave its key up; failing its job"
            );
            fail_unheard(
                st,
                id,
                "the runner of this job gave its instance up and never reported",
            );
        }
    }
}

/// A job goes to a runner whose poll promised to say that it is there. The first word
/// is due at once: the runner starts nothing before it, and a connection that died
/// while the poll was parked never brings one.
fn watch(st: &mut State, nonce: &str, now: Instant) {
    let until = now + lease_ttl();
    st.watched.insert(
        nonce.to_string(),
        Watch {
            until,
            heard: false,
        },
    );
    spawn_sweeper();
}

/// The runner of the job with this nonce says that it is there. Returns whether the
/// job is still its own.
fn heard(st: &mut State, nonce: &str, now: Instant) -> bool {
    if !st.by_nonce.contains_key(nonce) {
        return false;
    }
    let until = now + job_silence();
    let watch = Watch { until, heard: true };
    st.watched.insert(nonce.to_string(), watch);
    true
}

/// Take the jobs back whose runners are silent. One that no runner ever accepted goes
/// to the next runner. One that was running fails: whatever it had done outside is
/// done, and only the caller knows whether doing it again is right.
fn sweep_silent(st: &mut State, now: Instant) {
    let State {
        watched, by_nonce, ..
    } = &mut *st;
    watched.retain(|nonce, _| by_nonce.contains_key(nonce));
    let silent: Vec<(String, bool)> = watched
        .iter()
        .filter(|(_, watch)| watch.until < now)
        .map(|(nonce, watch)| (nonce.clone(), watch.heard))
        .collect();
    for (nonce, heard) in silent {
        st.watched.remove(&nonce);
        let id = st.by_nonce[&nonce];
        let job = st.jobs.get_mut(&id).expect("job present under lock");
        let arg_tree = job.arg_tree.clone();
        let starting = job.tenure.clone().filter(|tenure| {
            let owner = st.owners.get(tenure);
            owner.is_some_and(|owner| !owner.renewed)
        });
        if !heard {
            log_line!("caos-server: no runner accepted job {arg_tree}; offering it again");
            if let Some(tenure) = job.tenure.take() {
                release_owner(st, &tenure);
            }
            requeue(st, id, None);
        } else if job.tenure.is_none() {
            log_line!("caos-server: no word from the runner of job {arg_tree}; failing it");
            fail_unheard(st, id, "the runner of this job is gone");
        } else if let Some(tenure) = starting {
            log_line!("caos-server: owner {tenure} is gone before its first renewal");
            lapse_owner(st, &tenure);
        }
        // From its first renewal on, the lease watches a job of an instance.
    }
}

/// Sweep lapsed leases, and evict owners that have now been idle long enough
/// for a job that waited for them. One thread per process, started with the
/// first owner; it only ever takes the rendezvous lock, so an owner's death is
/// noticed within a second of its lease running out.
fn spawn_sweeper() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        std::thread::spawn(|| loop {
            std::thread::sleep(Duration::from_secs(1));
            sweeper_tick(&mut lock(), |st| {
                evict_idle_owners(st);
                evict_long_idle_owners(st, Instant::now());
            });
        });
    });
}

/// One pass of the sweeper. Eviction is optional work on the thread that expires
/// leases, so a panic in `evict` ends that pass's evictions, not the thread.
fn sweeper_tick(st: &mut State, evict: impl FnOnce(&mut State)) {
    sweep(st, Instant::now());
    sweep_silent(st, Instant::now());
    // The panic hook has already logged it.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| evict(st)));
}

/// `POST /runner/lease` — an owner's runner renewing its lease (or, with
/// `release`, giving the key up). A runner that gave its key up with a job under
/// way renews the same way until it has reported. 410 if the tenure is not live,
/// which is how a runner learns it was presumed dead and must stop.
///
/// With a `nonce` instead, the runner of that job says that it is there ([`heard`]).
/// 410 if the job is no longer its own ([`gone`]).
pub(crate) fn lease(authorization: Option<&str>, body: &str) -> Result<Vec<u8>, HttpError> {
    check_auth(authorization)?;
    let v: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| HttpError::new(400, format!("invalid lease json: {e}")))?;
    let tenure = v["tenure"].as_str().unwrap_or_default();
    let mut st = lock();
    if let Some(nonce) = v["nonce"].as_str() {
        return match heard(&mut st, nonce, Instant::now()) {
            true => Ok(b"{}".to_vec()),
            false => Err(gone(&st, nonce)),
        };
    }
    if v["release"].as_bool() == Some(true) {
        give_up(&mut st, tenure, Instant::now());
        return Ok(b"{}".to_vec());
    }
    if renew(&mut st, tenure, Instant::now()) {
        Ok(b"{}".to_vec())
    } else {
        Err(HttpError::new(410, "unknown or lapsed tenure"))
    }
}

/// `POST /runner/poll` — hang until a matching job, eviction, or TTL.
pub(crate) fn poll(authorization: Option<&str>, body: &str) -> Result<Vec<u8>, HttpError> {
    check_auth(authorization)?;
    let v: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| HttpError::new(400, format!("invalid poll json: {e}")))?;
    let mut required = arg_tree(&v["required"])?;
    // Only the authenticated worker advertisement can supply this capability.
    if required.contains_key(NATIVE_IDENTITY_ARG) {
        return Err(HttpError::new(
            400,
            "native identity is supplied via worker_image, not required",
        ));
    }
    let worker_image = poll_identity(&v["worker_image"])?;
    let mut lineage = match &v["lineage"] {
        serde_json::Value::Null => Vec::new(),
        serde_json::Value::Array(sets) => {
            sets.iter().map(arg_tree).collect::<Result<Vec<_>, _>>()?
        }
        serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_)
        | serde_json::Value::Object(_) => {
            return Err(HttpError::new(400, "lineage must be an array"))
        }
    };
    let ttl = Duration::from_millis(v["ttl_ms"].as_u64().unwrap_or(10_000))
        .clamp(MIN_POLL_TTL, MAX_POLL_TTL);
    // Short polls get a proportional margin; long ones cap out.
    let margin = (ttl / 5).min(MAX_POLL_MARGIN);

    let tenure = v["tenure"].as_str().map(str::to_string);
    let renews = v["renews"].as_bool() == Some(true);
    let machine = poll_machine(&v["machine"])?;

    let (reply_tx, reply_rx) = mpsc::channel();
    let poll_id = {
        let mut st = lock();
        // Keep the unbound scope for discovery, but publish it only after
        // admission succeeds, under this same lock. Rejected owner polls must
        // neither replace nor renew a selectable executable identity.
        let scope = required.clone();
        let publish = |st: &mut State| {
            let now = Instant::now();
            let busy: Vec<_> = st
                .jobs
                .values()
                .filter(|job| matches!(job.phase, Phase::Inflight))
                .map(|job| (job.image_ref.clone(), job.arg_entries.clone()))
                .collect();
            st.native_identities.retain(|identity| {
                !(identity.required == scope && worker_image.as_ref() == Some(&identity.image))
                    && (identity.until > now
                        || busy.iter().any(|(image, entries)| {
                            *image == identity.image
                                && native_scope_matches(&identity.required, entries)
                        }))
            });
            if let Some(image) = &worker_image {
                let sequence = st.next_id;
                st.next_id += 1;
                st.native_identities.push(NativeIdentity {
                    required: scope.clone(),
                    image: image.clone(),
                    until: now + ttl.max(Duration::from_secs(30)),
                    sequence,
                });
            }
        };
        if let Some(image) = &worker_image {
            required.insert(NATIVE_IDENTITY_ARG.to_string(), pool_oid(image));
            // Native ancestors execute the same binary; do not grant this to
            // generic polls, but preserve native lineage's eviction cascade.
            for ancestor in &mut lineage {
                ancestor.insert(NATIVE_IDENTITY_ARG.to_string(), pool_oid(image));
            }
        }
        if let Some(tenure) = &tenure {
            // An owner polls for ITS queue and nothing else: never the pending
            // table, which holds only jobs nobody owns.
            let id = st.next_id;
            st.next_id += 1;
            let nix_true_oid = pool_oid(caos_world::REQUIRED_NIX_VALUE);
            let pool_name = classify_poll_pool(
                &st,
                &required,
                &lineage,
                Some(tenure.as_str()),
                &nix_true_oid,
            );
            let poll = ParkedPoll {
                id,
                machine,
                required,
                lineage,
                matchable_until: Instant::now() + ttl - margin,
                reply: reply_tx,
                tenure: Some(tenure.clone()),
            };
            let parked = owner_poll(&mut st, tenure, poll)?;
            publish(&mut st);
            if !parked {
                // Answered from the queue at once (or evicted via Exit).
                return match reply_rx.recv() {
                    Ok(PollReply::Job(payload)) => {
                        // Under the lock from above: it is not reentrant.
                        consume_repoll_grace(&mut st, &pool_name, Instant::now());
                        reply_job(&mut st, &payload, renews)
                    }
                    Ok(PollReply::Exit) => Ok(br#"{"exit":true}"#.to_vec()),
                    Err(_) => Err(HttpError::new(500, "poll reply lost")),
                };
            }
            consume_repoll_grace(&mut st, &pool_name, Instant::now());
            id
        } else {
            publish(&mut st);
            let nix_true_oid = pool_oid(caos_world::REQUIRED_NIX_VALUE);
            let pool_name = classify_poll_pool(&st, &required, &lineage, None, &nix_true_oid);
            consume_repoll_grace(&mut st, &pool_name, Instant::now());
            // A pending job may already be waiting for exactly this runner.
            if let Some(id) = best_pending(&st, &required) {
                claim(&mut st, id, &reply_tx, machine.as_ref());
                match reply_rx.recv() {
                    Ok(PollReply::Job(payload)) => return reply_job(&mut st, &payload, renews),
                    _ => return Err(HttpError::new(500, "poll reply lost")),
                }
            }
            let id = st.next_id;
            st.next_id += 1;
            st.parked.push(ParkedPoll {
                id,
                machine,
                required,
                lineage,
                matchable_until: Instant::now() + ttl - margin,
                reply: reply_tx,
                tenure: None,
            });
            id
        }
    };

    match reply_rx.recv_timeout(ttl) {
        Ok(PollReply::Job(payload)) => reply_job(&mut lock(), &payload, renews),
        Ok(PollReply::Exit) => Ok(br#"{"exit":true}"#.to_vec()),
        Err(_) => {
            // TTL expired — but a matcher may have claimed us in the race window:
            // if we're no longer parked, a reply is (about to be) in the channel.
            let mut st = lock();
            if let Some(i) = st.parked.iter().position(|p| p.id == poll_id) {
                let poll = st.parked.remove(i);
                let now = Instant::now();
                let nix_true_oid = pool_oid(caos_world::REQUIRED_NIX_VALUE);
                let pool_name = classify_poll_pool(
                    &st,
                    &poll.required,
                    &poll.lineage,
                    poll.tenure.as_deref(),
                    &nix_true_oid,
                );
                push_repoll_grace(&mut st, pool_name, now);
                // An idle owner KEEPS its key: it polls again, and a job that
                // arrived in between waited in its queue. Only eviction,
                // a release or a lapse ends an ownership.
                if let Some(owner) = poll.tenure.as_ref().and_then(|t| st.owners.get_mut(t)) {
                    owner.parked = None;
                }
                Ok(br#"{"idle":true}"#.to_vec())
            } else {
                drop(st);
                match reply_rx.recv() {
                    Ok(PollReply::Job(payload)) => reply_job(&mut lock(), &payload, renews),
                    Ok(PollReply::Exit) => Ok(br#"{"exit":true}"#.to_vec()),
                    Err(_) => Err(HttpError::new(500, "poll reply lost")),
                }
            }
        }
    }
}

/// An owner's poll: answer it from the owner's queue now, or park it. Returns
/// whether it was parked (`false` means the reply is already in its channel).
///
/// Polling renews the lease, and a poll for a tenure that is not live is an
/// error rather than a wait: its owner lapsed or was evicted, the key may
/// already belong to someone else, and the runner must stop.
fn owner_poll(st: &mut State, tenure: &str, poll: ParkedPoll) -> Result<bool, HttpError> {
    if let Some(owner) = st.owners.get(tenure) {
        if let Some(identity) = owner.key.split('/').nth(2) {
            if poll.required.get(NATIVE_IDENTITY_ARG).map(String::as_str) != Some(identity) {
                return Err(HttpError::new(
                    409,
                    "native tenure belongs to a different executable digest",
                ));
            }
        }
    }
    let Some(owner) = st.owners.get_mut(tenure) else {
        return Err(HttpError::new(410, "unknown or lapsed tenure"));
    };
    if owner.current.is_some() {
        // A runner polls only after it has posted its result, and a result
        // that keeps the tenure clears `current`.
        return Err(HttpError::new(409, "tenure has a job in flight"));
    }
    owner.lease_until = Instant::now() + lease_ttl();
    if let Some(id) = take_next(st, tenure) {
        let owner = st.owners.get_mut(tenure).expect("owner present under lock");
        owner.current = Some(id);
        owner.idle_since = None;
        st.jobs.get_mut(&id).expect("job present under lock").tenure = Some(tenure.to_string());
        claim(st, id, &poll.reply, poll.machine.as_ref());
        return Ok(false);
    }
    // `offer_job` can only evict an owner that is parked when a job is
    // enqueued. An owner that was busy then parks here with that job still
    // pending, so it is evicted now rather than holding its slot against it —
    // if it has been idle long enough. Otherwise it parks, and the sweep
    // evicts it once it has been ([`evict_idle_owners`]).
    let now = Instant::now();
    let waiting = if evictable(st, tenure, now) {
        first_waiting(st, &poll.lineage, now)
    } else {
        None
    };
    if let Some(id) = waiting {
        st.jobs.get_mut(&id).expect("job present under lock").kicked = true;
        eprintln!(
            "caos-server: evicting owner {tenure} (key {}) as it parks, for waiting job {}",
            owner_key(st, tenure),
            st.jobs[&id].arg_tree
        );
        release_owner(st, tenure);
        let _ = poll.reply.send(PollReply::Exit);
        return Ok(false);
    }
    let owner = st.owners.get_mut(tenure).expect("owner present under lock");
    owner.parked = Some(poll.id);
    st.parked.push(poll);
    Ok(true)
}

/// Whether `tenure`'s owner may be evicted at `now`: it is idle, and has been
/// for at least its image's idle period, or `evict_after_idle` when its image
/// declares none.
fn evictable(st: &State, tenure: &str, now: Instant) -> bool {
    st.owners.get(tenure).is_some_and(|owner| {
        let keep = owner.evict_after_idle.unwrap_or(st.evict_after_idle);
        owner
            .idle_since
            .is_some_and(|since| now.saturating_duration_since(since) >= keep)
    })
}

/// Since when `tenure`'s owner has been idle; `None` while it has a job.
fn idle_since(st: &State, tenure: &str) -> Option<Instant> {
    st.owners.get(tenure).and_then(|owner| owner.idle_since)
}

/// The pending job first in dispatch order (priority, then age), not already
/// the reason for an eviction, that a runner with this lineage could make room
/// for by leaving. A generic runner makes no room for a job that generic
/// runners may not take (host work, or a requeue's defer-generic window).
fn first_waiting(st: &State, lineage: &[ArgTree], now: Instant) -> Option<u64> {
    let full = full_clients(st);
    st.jobs
        .iter()
        .filter(|(_, job)| match job.phase {
            Phase::Pending { deadline, .. } => now < deadline && !job.kicked,
            Phase::Inflight | Phase::Queued => false,
        })
        .filter(|(_, job)| !held_by(&full, job))
        .filter(|(_, job)| {
            let block_generic = !job.allow_generic
                || matches!(
                    job.phase,
                    Phase::Pending {
                        defer_generic_until: Some(until),
                        ..
                    } if until > now
                );
            lineage
                .iter()
                .any(|l| !(block_generic && l.is_empty()) && matches(l, &job.arg_entries))
        })
        .min_by_key(|(_, job)| dispatch_order(job, now))
        .map(|(&id, _)| id)
}

/// Evict every parked owner that has now been idle for `evict_after_idle` and
/// that a waiting job could use the slot of: one owner per job, in dispatch
/// order, the owner idle longest first. This is the deferred half of the two eviction points (`offer_job`,
/// `owner_poll`), each of which skips an owner idle for less than that; the
/// sweep runs it every second.
fn evict_idle_owners(st: &mut State) {
    let now = Instant::now();
    loop {
        let found = st
            .parked
            .iter()
            .filter(|p| now < p.matchable_until)
            .filter_map(|p| p.tenure.as_ref().map(|t| (p, t)))
            .filter(|(_, t)| evictable(st, t, now))
            .filter_map(|(p, t)| first_waiting(st, &p.lineage, now).map(|id| (p.id, t, id)))
            .min_by_key(|(_, t, _)| idle_since(st, t))
            .map(|(poll, t, id)| (poll, t.clone(), id));
        let Some((poll_id, tenure, id)) = found else {
            return;
        };
        let position = st
            .parked
            .iter()
            .position(|p| p.id == poll_id)
            .expect("poll present under lock");
        let poll = st.parked.remove(position);
        st.jobs.get_mut(&id).expect("job present under lock").kicked = true;
        log_line!(
            "caos-server: evicting idle owner {tenure} (key {}) for waiting job {}",
            owner_key(st, &tenure),
            st.jobs[&id].arg_tree
        );
        release_owner(st, &tenure);
        let _ = poll.reply.send(PollReply::Exit);
    }
}

/// Evict every parked owner that has been idle for [`State::owner_idle_max`], or for its
/// image's own idle period if that is longer. No job is needed for it.
fn evict_long_idle_owners(st: &mut State, now: Instant) {
    let Some(max) = st.owner_idle_max else {
        return;
    };
    let long_idle = |tenure: &String| {
        st.owners.get(tenure).is_some_and(|owner| {
            let max = owner.evict_after_idle.map_or(max, |own| own.max(max));
            owner
                .idle_since
                .is_some_and(|since| now.saturating_duration_since(since) >= max)
        })
    };
    let found: Vec<u64> = st
        .parked
        .iter()
        .filter(|p| now < p.matchable_until && p.tenure.as_ref().is_some_and(long_idle))
        .map(|p| p.id)
        .collect();
    for id in found {
        let position = st.parked.iter().position(|p| p.id == id);
        let poll = (st.parked).remove(position.expect("poll present under lock"));
        let tenure = poll.tenure.expect("an owner's poll");
        log_line!(
            "caos-server: evicting owner {tenure} (key {}), idle for too long",
            owner_key(st, &tenure)
        );
        release_owner(st, &tenure);
        let _ = poll.reply.send(PollReply::Exit);
    }
}

/// The best pending job this poll's required set matches (respecting a
/// requeue's defer-generic window), if any: highest effective priority, then
/// oldest.
fn best_pending(st: &State, required: &ArgTree) -> Option<u64> {
    let now = Instant::now();
    let full = full_clients(st);
    st.jobs
        .iter()
        .filter(|(_, job)| match job.phase {
            Phase::Pending {
                deadline,
                defer_generic_until,
            } => {
                now < deadline
                    && !(required.is_empty()
                        && (!job.allow_generic
                            || defer_generic_until.is_some_and(|until| until > now)))
            }
            Phase::Inflight | Phase::Queued => false,
        })
        .filter(|(_, job)| matches(required, &job.arg_entries) && !held_by(&full, job))
        .min_by_key(|(_, job)| dispatch_order(job, now))
        .map(|(&id, _)| id)
}

/// Wrap a job payload as the poll response `{"job": {...}}`. A runner that `renews`
/// is told that this server listens, and is watched from now on.
fn reply_job(st: &mut State, payload: &str, renews: bool) -> Result<Vec<u8>, HttpError> {
    let mut job: serde_json::Value = serde_json::from_str(payload)
        .map_err(|e| HttpError::new(500, format!("job payload: {e}")))?;
    if renews {
        watch(
            st,
            job["nonce"].as_str().unwrap_or_default(),
            Instant::now(),
        );
        job["renew"] = serde_json::Value::Bool(true);
    }
    Ok(serde_json::json!({ "job": job }).to_string().into_bytes())
}

/// Parse a JSON object of string → string into an [`ArgTree`].
fn arg_tree(v: &serde_json::Value) -> Result<ArgTree, HttpError> {
    match v {
        serde_json::Value::Null => Ok(ArgTree::new()),
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                v.as_str()
                    .map(|s| (k.clone(), s.to_string()))
                    .ok_or_else(|| HttpError::new(400, format!("arg {k:?} is not a string")))
            })
            .collect(),
        serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_)
        | serde_json::Value::Array(_) => {
            Err(HttpError::new(400, "required args must be an object"))
        }
    }
}

/// `POST /runner/result` — a runner reporting on a job it was handed: a result,
/// a failure, or a requeue (it can't run the job; put it back for someone who
/// can). First post per nonce wins; a consumed or unknown nonce gets 410.
pub(crate) fn result(authorization: Option<&str>, body: &str) -> Result<Vec<u8>, HttpError> {
    check_auth(authorization)?;
    let v: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| HttpError::new(400, format!("invalid result json: {e}")))?;
    // `req` is the wire field name; its value is the ArgTree hash.
    let arg_tree = v["req"].as_str().unwrap_or_default();
    let nonce = v["nonce"].as_str().unwrap_or_default();
    if arg_tree.is_empty() || nonce.is_empty() {
        return Err(HttpError::new(400, "result missing req/nonce"));
    }

    let mut st = lock();
    let Some(&id) = st.by_nonce.get(nonce) else {
        let error = gone(&st, nonce);
        // Its runner has nothing left to stop.
        st.cancelled.remove(nonce);
        return Err(error);
    };
    if st.jobs[&id].arg_tree != arg_tree {
        return Err(HttpError::new(410, "nonce does not belong to this req"));
    }

    if valid_native_image(&st.jobs[&id].image_ref)
        && v["worker_image"].as_str() != Some(st.jobs[&id].image_ref.as_str())
    {
        // End the flight rather than letting a bad producer hang its waiters.
        let job = remove_job(&mut st, id);
        if let Some(tenure) = &job.tenure {
            release_owner(&mut st, tenure);
        }
        offer_held(&mut st, &job.clients);
        let _ = job.events.send(DispatchEvent::Outcome(Outcome::Failed(
            "native result worker_image does not match bound executable digest".to_string(),
        )));
        return Err(HttpError::new(
            409,
            "native result worker_image does not match bound executable digest",
        ));
    }

    if v["requeue"].as_bool() == Some(true) {
        let defer = Duration::from_millis(
            v["defer_generic_ms"]
                .as_u64()
                .unwrap_or(DEFAULT_DEFER_GENERIC.as_millis() as u64),
        );
        // A runner that cannot run a keyed job does not own its key either.
        if let Some(tenure) = st.jobs.get_mut(&id).and_then(|job| job.tenure.take()) {
            release_owner(&mut st, &tenure);
        }
        requeue(&mut st, id, Some(defer));
        return Ok(b"{}".to_vec());
    }

    let image = st.jobs[&id].image_ref.clone();
    let entries = st.jobs[&id].arg_entries.clone();
    if valid_native_image(&image) {
        for identity in &mut st.native_identities {
            if identity.image == image && native_scope_matches(&identity.required, &entries) {
                identity.until = identity.until.max(Instant::now() + Duration::from_secs(30));
            }
        }
    }
    let was_inflight = matches!(st.jobs[&id].phase, Phase::Inflight);
    let nix_true_oid = pool_oid(caos_world::REQUIRED_NIX_VALUE);
    let completed_pool = classify_job_pool(&st, &st.jobs[&id], &nix_true_oid);
    let job = remove_job(&mut st, id);
    if was_inflight {
        push_repoll_grace(&mut st, completed_pool, Instant::now());
    }
    RUN_SECONDS.observe(job.probe, job.since.elapsed());
    // Whether its runner stays the owner is the runner's word, not a guess: a
    // resident worker's `caos next` posts with `keep` and then polls for its
    // queue, and anything else is a runner that is done with the key, so the
    // key is released and whatever queued behind this job is offered afresh.
    // The image's own idle period rides with `keep` (its runner reads
    // CAOS_RESIDENT_IDLE_SECS); the server caps it.
    if let Some(tenure) = &job.tenure {
        let idle = v["evict_after_idle_secs"]
            .as_u64()
            .map(|secs| Duration::from_secs(secs).min(evict_after_idle_max()));
        settle_owner_idle(&mut st, tenure, v["keep"].as_bool() == Some(true), idle);
    }
    offer_held(&mut st, &job.clients);
    drop(st);
    // Sent before the outcome, and on the failing path too: perf data from a
    // run that died is the case you most want it for. The outcome ends the
    // dispatch loop, so a note after it would never be read.
    if let Some(oid) = v["out_trace"].as_str().filter(|oid| is_object_hash(oid)) {
        let _ = job
            .events
            .send(DispatchEvent::Note(Note::OutTrace(oid.to_string())));
    }
    let outcome = if v["ok"].as_bool() == Some(true) {
        match v["result"].as_str() {
            Some(result) if !result.trim().is_empty() => Outcome::Done(result.trim().to_string()),
            _ => Outcome::Failed("runner posted ok without a result".to_string()),
        }
    } else {
        let error = v["error"].as_str().unwrap_or("unspecified failure");
        let log = v["log"].as_str().unwrap_or_default();
        let message = if log.is_empty() {
            format!("worker failed: {error}")
        } else {
            format!("worker failed: {error}\n{log}")
        };
        Outcome::Failed(message)
    };
    let _ = job.events.send(DispatchEvent::Outcome(outcome));
    Ok(b"{}".to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pairs: &[(&str, &str)]) -> ArgTree {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_mistyped_timeout_is_an_error_and_not_the_default() {
        use std::os::unix::ffi::OsStringExt;

        let parse = |value: Option<&str>| parse_secs("CAOS_X_SECS", value.map(OsString::from));
        for (value, expected) in [
            (None, None),
            (Some(""), None),
            (Some("  "), None),
            (Some("7200"), Some(7200)),
            (Some(" 15\n"), Some(15)),
            (Some("0"), Some(0)),
        ] {
            assert_eq!(parse(value), Ok(expected), "{value:?}");
        }
        for value in ["2h", "7200s", "-1", "1.5", "1 0", "18446744073709551616"] {
            assert_eq!(
                parse(Some(value)),
                Err(format!(
                    "CAOS_X_SECS must be a whole number of seconds, not {value:?}"
                )),
            );
        }
        let not_unicode = OsString::from_vec(vec![b'1', 0xff]);
        assert!(parse_secs("CAOS_X_SECS", Some(not_unicode)).is_err());
    }

    #[test]
    fn native_identity_owner_admission_precedes_publication_and_renewal() {
        let required = args(&[("base", &"9".repeat(40))]);
        let good = format!("native@sha256:{}", "1".repeat(64));
        let wrong = format!("native@sha256:{}", "2".repeat(64));
        let tenure = "native-admission-test";
        let call = |image: &str| {
            poll(
                None,
                &serde_json::json!({
                    "required": required, "worker_image": image,
                    "tenure": tenure, "ttl_ms": 10
                })
                .to_string(),
            )
        };
        // No owner: a rejected advertisement cannot create discovery state.
        assert_eq!(call(&good).unwrap_err().status(), 410);
        assert!(native_identity(&required).is_err());
        {
            let mut st = lock();
            st.owners.insert(
                tenure.into(),
                Owner {
                    key: format!("base/affinity/{}", pool_oid(&good)),
                    lease_until: Instant::now() + Duration::from_secs(60),
                    renewed: false,
                    queue: VecDeque::new(),
                    current: None,
                    parked: None,
                    idle_since: None,
                    evict_after_idle: None,
                },
            );
        }
        // Live tenure with the wrong digest must not publish either.
        assert_eq!(call(&wrong).unwrap_err().status(), 409);
        assert!(native_identity(&required).is_err());
        call(&good).unwrap();
        assert_eq!(native_identity(&required).unwrap(), good);
        let snapshot = || {
            let st = lock();
            let identity = st
                .native_identities
                .iter()
                .find(|i| i.required == required)
                .unwrap();
            (identity.sequence, identity.until)
        };
        let before = snapshot();
        assert_eq!(call(&wrong).unwrap_err().status(), 409);
        assert_eq!(snapshot(), before);
        // Even a matching digest cannot renew while its owner is busy.
        lock().owners.get_mut(tenure).unwrap().current = Some(u64::MAX);
        assert_eq!(call(&good).unwrap_err().status(), 409);
        assert_eq!(snapshot(), before);
        lock().owners.get_mut(tenure).unwrap().current = None;
        call(&good).unwrap();
        let renewed = snapshot();
        assert!(renewed.0 > before.0 && renewed.1 > before.1);
        {
            let mut st = lock();
            release_owner(&mut st, tenure);
        }
        assert_eq!(call(&good).unwrap_err().status(), 410);
        assert_eq!(snapshot(), renewed);
        assert_eq!(native_identity(&required).unwrap(), good);
        lock().native_identities.retain(|i| i.required != required);
    }

    #[test]
    fn native_expired_capability_is_not_revived_by_an_unrelated_busy_worker() {
        let mut st = State::default();
        let image = format!("native@sha256:{}", "a".repeat(64));
        let required = args(&[("base", "native"), ("required-zone", "one")]);
        st.native_identities.push(NativeIdentity {
            required: required.clone(),
            image: image.clone(),
            until: Instant::now() - Duration::from_secs(1),
            sequence: 0,
        });
        let entries = args(&[
            ("base", "native"),
            ("required-zone", "two"),
            (NATIVE_IDENTITY_ARG, &pool_oid(&image)),
        ]);
        let (id, _events) = submit(&mut st, entries, "unrelated");
        st.jobs.get_mut(&id).unwrap().image_ref = image;
        st.jobs.get_mut(&id).unwrap().phase = Phase::Inflight;
        assert!(discover_native(&st, &required).is_err());
        st.jobs
            .get_mut(&id)
            .unwrap()
            .arg_entries
            .insert("required-zone".into(), "one".into());
        assert!(
            discover_native(&st, &required).is_ok(),
            "matching busy scope keeps identity live"
        );
        st.jobs.remove(&id);
        assert!(discover_native(&st, &required).is_err());
    }

    #[test]
    fn native_digest_capability_fences_generic_other_binary_and_affinity() {
        let image = format!("native@sha256:{}", "b".repeat(64));
        let other = format!("native@sha256:{}", "c".repeat(64));
        let job = args(&[
            ("base", "native"),
            ("affinity", "instance"),
            (NATIVE_IDENTITY_ARG, &pool_oid(&image)),
        ]);
        assert!(!matches(&ArgTree::new(), &job));
        assert!(!matches(
            &args(&[(NATIVE_IDENTITY_ARG, &pool_oid(&other))]),
            &job
        ));
        let mut runner = args(&[("base", "native"), (NATIVE_IDENTITY_ARG, &pool_oid(&image))]);
        assert!(matches(&runner, &job));
        let first = job_key(&job);
        runner.insert("affinity".into(), "instance".into());
        runner.insert(NATIVE_IDENTITY_ARG.into(), pool_oid(&other));
        assert_ne!(first, job_key(&runner));
    }

    /// An owner that asks while its queue holds a job is answered at once. This goes
    /// through [`poll`], which takes the rendezvous lock itself: taking it again while
    /// it holds it would stop every runner call of the server.
    #[test]
    fn a_poll_with_a_job_waiting_does_not_lock_twice() {
        let key = "a-poll-with-a-job-waiting";
        let (tenure, first, second) = {
            let mut st = lock();
            let _claimed = park_generic(&mut st);
            let (first, _) = submit(&mut st, keyed(key), "first");
            let tenure = st.jobs[&first].tenure.clone().expect("claimed");
            let (second, _) = submit(&mut st, keyed(key), "second");
            settle_owner(&mut st, &tenure, true);
            (tenure, first, second)
        };
        let (done, answer) = mpsc::channel();
        let body = serde_json::json!({ "tenure": tenure, "ttl_ms": 1000 }).to_string();
        std::thread::spawn(move || done.send(poll(None, &body).map_err(|e| e.status())));
        let answer = answer
            .recv_timeout(Duration::from_secs(10))
            .expect("the poll hangs")
            .expect("the poll fails");
        let answer: serde_json::Value = serde_json::from_slice(&answer).unwrap();
        assert_eq!(answer["job"]["req"], "second");
        let mut st = lock();
        release_owner(&mut st, &tenure);
        remove_job(&mut st, first);
        remove_job(&mut st, second);
    }

    /// A native runner killed while its poll was parked is still handed the next
    /// job. Only the lease ends that, so it must not be the one for cold starts.
    #[test]
    fn a_native_owner_starts_with_the_ordinary_lease() {
        let lease = |image: &str| {
            let mut st = State::default();
            let entries = args(&[("base", "b"), ("affinity", "a")]);
            let (id, _events) = submit(&mut st, entries, "first-lease");
            st.jobs.get_mut(&id).unwrap().image_ref = image.to_string();
            let (reply, _answer) = mpsc::channel();
            claim(&mut st, id, &reply, None);
            let owner = st.owners.values().next().expect("the job is keyed");
            owner.lease_until.duration_since(Instant::now())
        };
        assert!(lease(&format!("native@sha256:{}", "d".repeat(64))) <= lease_ttl());
        assert!(lease("localhost:5000/image") > lease_ttl());
    }

    /// `/metrics` is what the Datadog agent's openmetrics check parses: a gauge
    /// per phase and the parked-poll gauge, each declared with its TYPE.
    #[test]
    fn metrics_expose_every_phase_the_parked_polls_and_the_generic_slots() {
        let text = metrics();
        for phase in ["pending", "queued", "inflight"] {
            for band in ["high", "normal", "low"] {
                assert!(
                    text.contains(&format!(
                        "caos_runner_jobs{{phase=\"{phase}\",priority=\"{band}\"}} "
                    )),
                    "{text}"
                );
            }
        }
        assert!(text.contains("# TYPE caos_runner_jobs gauge"), "{text}");
        assert!(
            text.contains("# TYPE caos_runner_parked_polls gauge"),
            "{text}"
        );
        for state in ["busy", "idle"] {
            assert!(
                text.contains(&format!("caos_runner_generic_slots{{state=\"{state}\"}} ")),
                "{text}"
            );
        }
    }

    /// Macs and native runners name no `required-*` pool in every poll, but the
    /// Linux hosts that scale on these counts cannot do their work.
    #[test]
    fn generic_slots_leave_out_host_and_native_work() {
        let now = Instant::now();
        let mut st = State::default();
        let _generic = park_generic(&mut st);
        assert_eq!(generic_slots(&st), (0, 1));

        let mut required = Vec::new();
        for image in ["host://darwin-arm64/xcode", native_image().as_str()] {
            required.push(ArgTree::from([("base".to_string(), pool_oid(image))]));
        }
        required.push(ArgTree::from([(
            "required-pool".to_string(),
            pool_oid("test"),
        )]));
        for (id, required) in (100..).zip(required) {
            st.parked.push(ParkedPoll {
                id,
                machine: None,
                required,
                lineage: Vec::new(),
                matchable_until: now + Duration::from_secs(60),
                reply: mpsc::channel().0,
                tenure: None,
            });
        }
        assert_eq!(generic_slots(&st), (0, 1));

        let mac = mac_job("darwin-arm64/xcode", &native_image(), Phase::Inflight, now);
        st.jobs.insert(9001, mac);
        let mut host = mac_job("darwin-arm64/xcode", &native_image(), Phase::Inflight, now);
        host.image_ref = "host://darwin-arm64/xcode".to_string();
        host.arg_entries = ArgTree::new();
        st.jobs.insert(9002, host);
        assert_eq!(generic_slots(&st), (0, 1));

        // Ordinary work goes to the generic poll at once: its slot is busy now.
        pend(&mut st, "linux", 0, Duration::from_secs(1));
        assert_eq!(generic_slots(&st), (1, 0));
    }

    /// A job that names a pool is invisible to the generic runner, which is the
    /// whole mechanism: without it, capping the general pool deadlocks the
    /// moment every slot holds a test waiting on a child.
    #[test]
    fn a_pool_arg_excludes_the_generic_runner_and_admits_only_that_pool() {
        let oid = |s: &str| s.repeat(40 / s.len());
        let generic = ArgTree::new();
        let test_pool = ArgTree::from([("required-pool".to_string(), oid("a"))]);

        let ordinary = ArgTree::from([("base".to_string(), oid("b"))]);
        let pooled = ArgTree::from([
            ("base".to_string(), oid("b")),
            ("required-pool".to_string(), oid("a")),
        ]);

        // The generic runner takes ordinary work and nothing that named a pool.
        assert!(matches(&generic, &ordinary));
        assert!(!matches(&generic, &pooled));
        // The test pool takes its own work and nothing else — so it never
        // steals capacity from the general pool either.
        assert!(matches(&test_pool, &pooled));
        assert!(!matches(&test_pool, &ordinary));
        // A pool arg whose VALUE differs is a different pool, not a wildcard.
        let other = ArgTree::from([
            ("base".to_string(), oid("b")),
            ("required-pool".to_string(), oid("c")),
        ]);
        assert!(!matches(&test_pool, &other));
    }

    // ---- keyed dispatch (design/daemons.md) ----

    fn keyed(instance: &str) -> ArgTree {
        args(&[("base", "image"), ("affinity", instance)])
    }

    /// Dispatch-side: a pending keyed job, offered. Returns its id and the
    /// receiver its outcome would arrive on.
    fn submit(st: &mut State, entries: ArgTree, tag: &str) -> (u64, mpsc::Receiver<DispatchEvent>) {
        submit_with_priority(st, entries, tag, 0)
    }

    fn submit_with_priority(
        st: &mut State,
        entries: ArgTree,
        tag: &str,
        priority: i32,
    ) -> (u64, mpsc::Receiver<DispatchEvent>) {
        let (events, rx) = mpsc::channel();
        let id = st.next_id;
        st.next_id += 1;
        st.by_nonce.insert(format!("nonce-{id}"), id);
        st.jobs.insert(
            id,
            Job {
                arg_tree: tag.to_string(),
                image_ref: "image".to_string(),
                key: job_key(&entries),
                arg_entries: entries,
                allow_generic: true,
                secrets: Vec::new(),
                nonce: format!("nonce-{id}"),
                phase: Phase::Pending {
                    deadline: Instant::now() + Duration::from_secs(60),
                    defer_generic_until: None,
                },
                enqueued: Instant::now(),
                priority,
                clients: Vec::new(),
                since: Instant::now(),
                probe: false,
                reader_digests: Vec::new(),
                started: false,
                events,
                tenure: None,
                kicked: false,
                machine: None,
                call: None,
            },
        );
        offer_job(st, id);
        (id, rx)
    }

    /// A parked generic poll, the way runnerd's is.
    fn park_generic(st: &mut State) -> mpsc::Receiver<PollReply> {
        let (reply, rx) = mpsc::channel();
        let id = st.next_id;
        st.next_id += 1;
        st.parked.push(ParkedPoll {
            machine: None,
            id,
            required: ArgTree::new(),
            lineage: Vec::new(),
            matchable_until: Instant::now() + Duration::from_secs(60),
            reply,
            tenure: None,
        });
        rx
    }

    /// A generic poll from the machine `name`, with so many processors free.
    fn park_on(st: &mut State, name: &str, free: i64) -> mpsc::Receiver<PollReply> {
        let rx = park_generic(st);
        st.parked.last_mut().expect("just parked").machine = Some(Machine {
            id: name.to_string(),
            free_millicpus: free * 1000,
        });
        rx
    }

    fn got_job(poll: &mpsc::Receiver<PollReply>) -> bool {
        matches!(poll.try_recv(), Ok(PollReply::Job(_)))
    }

    #[test]
    fn a_job_goes_to_the_machine_with_the_most_free_processors() {
        let mut st = State::default();
        let idle = park_on(&mut st, "idle", 14);
        let busy = park_on(&mut st, "busy", 2);
        let silent = park_generic(&mut st);
        let overloaded = park_on(&mut st, "overloaded", 0);
        let mut jobs = Vec::new();
        for (tag, poll) in ["a", "b", "c", "d"]
            .iter()
            .zip([&idle, &busy, &overloaded, &silent])
        {
            jobs.push(submit(&mut st, args(&[("base", tag)]), tag));
            assert!(got_job(poll), "{tag}");
        }
    }

    /// Jobs that arrive together are shared out before any of them shows in the
    /// machines' own numbers. One that has ended counts no more.
    #[test]
    fn jobs_that_arrive_together_do_not_all_go_to_one_machine() {
        let mut st = State::default();
        let large: Vec<_> = (0..4).map(|_| park_on(&mut st, "large", 10)).collect();
        let small: Vec<_> = (0..4).map(|_| park_on(&mut st, "small", 7)).collect();
        let taken =
            |polls: &[mpsc::Receiver<PollReply>]| polls.iter().filter(|p| got_job(p)).count();
        let jobs: Vec<_> = (0..4)
            .map(|n| submit(&mut st, args(&[("base", "b")]), &n.to_string()))
            .collect();
        assert_eq!((taken(&large), taken(&small)), (3, 1));
        for (id, _) in &jobs {
            remove_job(&mut st, *id);
        }
        let _job = submit(&mut st, args(&[("base", "b")]), "after");
        assert_eq!((taken(&large), taken(&small)), (1, 0));
    }

    /// A warm runner for the job still comes first, however busy its machine is.
    #[test]
    fn a_more_specific_poll_beats_a_free_machine() {
        let mut st = State::default();
        let warm = park_on(&mut st, "busy", 0);
        st.parked.last_mut().unwrap().required = args(&[("base", "b")]);
        let generic = park_on(&mut st, "idle", 16);
        let _job = submit(&mut st, args(&[("base", "b")]), "job");
        assert!(got_job(&warm));
        assert!(!got_job(&generic));
    }

    #[test]
    fn a_poll_may_leave_its_machine_out_but_not_garble_it() {
        let read = |text: &str| poll_machine(&serde_json::from_str(text).unwrap());
        assert_eq!(
            read("null").unwrap_or_else(|e| panic!("{}", e.message())),
            None
        );
        assert!(read(r#"{"id":"m","free_millicpus":1500}"#).is_ok_and(|m| m.is_some()));
        for bad in [
            r#"{"id":"m"}"#,
            r#"{"free_millicpus":1}"#,
            r#"{"id":"m","free_millicpus":-1}"#,
        ] {
            assert!(read(bad).is_err(), "{bad}");
        }
    }

    /// An owner's poll, the way `caos next` makes it. `true` if it parked.
    fn owner_polls(st: &mut State, tenure: &str) -> (bool, mpsc::Receiver<PollReply>) {
        let (reply, rx) = mpsc::channel();
        let id = st.next_id;
        st.next_id += 1;
        let poll = ParkedPoll {
            machine: None,
            id,
            required: keyed("a"),
            lineage: vec![ArgTree::new()],
            matchable_until: Instant::now() + Duration::from_secs(60),
            reply,
            tenure: Some(tenure.to_string()),
        };
        let Ok(parked) = owner_poll(st, tenure, poll) else {
            panic!("the tenure is not live");
        };
        (parked, rx)
    }

    fn answered_job(rx: &mpsc::Receiver<PollReply>) -> serde_json::Value {
        match rx.try_recv() {
            Ok(PollReply::Job(payload)) => serde_json::from_str(&payload).expect("payload json"),
            _ => panic!("the poll was not answered with a job"),
        }
    }

    fn tenure_of(st: &State, key: &str) -> String {
        st.by_key.get(key).cloned().expect("the key has an owner")
    }

    /// Two first messages for one instance, and two generic runners waiting:
    /// exactly one runner claims, and the second message queues instead of
    /// starting a second container.
    #[test]
    fn concurrent_first_messages_claim_once() {
        let mut st = State::default();
        let first = park_generic(&mut st);
        let second = park_generic(&mut st);
        let (j1, _r1) = submit(&mut st, keyed("a"), "one");
        let (j2, _r2) = submit(&mut st, keyed("a"), "two");
        let answered: Vec<_> = [&first, &second]
            .iter()
            .filter_map(|rx| rx.try_recv().ok())
            .collect();
        assert_eq!(answered.len(), 1, "exactly one runner was handed a job");
        assert!(matches!(st.jobs[&j1].phase, Phase::Inflight));
        assert!(matches!(st.jobs[&j2].phase, Phase::Queued));
        assert_eq!(st.owners.len(), 1);
    }

    /// While the owner is busy, a message for its key waits in the owner's queue
    /// and a generic runner that is parked and idle does NOT get it.
    #[test]
    fn a_busy_owner_queues_rather_than_spills() {
        let mut st = State::default();
        let owner = park_generic(&mut st);
        let (j1, _r1) = submit(&mut st, keyed("a"), "one");
        answered_job(&owner);
        let spare = park_generic(&mut st);
        let (j2, _r2) = submit(&mut st, keyed("a"), "two");
        assert!(matches!(st.jobs[&j2].phase, Phase::Queued));
        assert!(
            spare.try_recv().is_err(),
            "the spare runner was offered a keyed job"
        );
        assert_eq!(
            st.owners[&tenure_of(&st, &job_key(&keyed("a")).unwrap())].queue,
            [j2]
        );
        assert!(matches!(st.jobs[&j1].phase, Phase::Inflight));
    }

    /// The owner is handed its queue one job at a time, in arrival order, and
    /// is never answered idle while work waits.
    #[test]
    fn the_queue_is_served_in_arrival_order() {
        let mut st = State::default();
        let first = park_generic(&mut st);
        let (j1, _r1) = submit(&mut st, keyed("a"), "one");
        let tenure = answered_job(&first)["tenure"].as_str().unwrap().to_string();
        let (_j2, _r2) = submit(&mut st, keyed("a"), "two");
        let (_j3, _r3) = submit(&mut st, keyed("a"), "three");

        // `caos next`: post the result and keep the tenure, then poll.
        st.jobs.remove(&j1);
        settle_owner(&mut st, &tenure, true);
        let (parked, rx) = owner_polls(&mut st, &tenure);
        assert!(!parked, "work was waiting, so the poll is answered at once");
        let two = answered_job(&rx);
        assert_eq!(two["req"], "two");
        assert_eq!(
            two["tenure"],
            tenure.as_str(),
            "the same ownership, a new job"
        );

        let (j2, _) = st
            .jobs
            .iter()
            .find(|(_, j)| j.arg_tree == "two")
            .map(|(i, j)| (*i, j.nonce.clone()))
            .unwrap();
        st.jobs.remove(&j2);
        settle_owner(&mut st, &tenure, true);
        let (_, rx) = owner_polls(&mut st, &tenure);
        assert_eq!(answered_job(&rx)["req"], "three");
    }

    /// A parked owner is handed a message the moment it arrives.
    #[test]
    fn a_parked_owner_gets_a_new_message_at_once() {
        let mut st = State::default();
        let first = park_generic(&mut st);
        let (j1, _r1) = submit(&mut st, keyed("a"), "one");
        let tenure = answered_job(&first)["tenure"].as_str().unwrap().to_string();
        st.jobs.remove(&j1);
        settle_owner(&mut st, &tenure, true);
        let (parked, rx) = owner_polls(&mut st, &tenure);
        assert!(parked);
        let (_j2, _r2) = submit(&mut st, keyed("a"), "two");
        assert_eq!(answered_job(&rx)["req"], "two");
    }

    /// A result that does not keep the tenure ends the ownership, and what
    /// queued behind it is offered to the pool again, unowned.
    #[test]
    fn a_result_without_keep_releases_the_key() {
        let mut st = State::default();
        let first = park_generic(&mut st);
        let (j1, _r1) = submit(&mut st, keyed("a"), "one");
        let tenure = answered_job(&first)["tenure"].as_str().unwrap().to_string();
        let (j2, _r2) = submit(&mut st, keyed("a"), "two");
        st.jobs.remove(&j1);
        settle_owner(&mut st, &tenure, false);
        assert!(st.owners.is_empty() && st.by_key.is_empty());
        assert!(
            matches!(st.jobs[&j2].phase, Phase::Pending { .. }),
            "unowned again"
        );
        // The next generic runner to arrive takes it and owns the key afresh.
        let later = park_generic(&mut st);
        offer_job(&mut st, j2);
        assert_eq!(answered_job(&later)["req"], "two");
        assert_eq!(st.owners.len(), 1);
    }

    /// A lapsed lease fails the job in flight (uncacheably, as an outcome the
    /// caller sees) and re-dispatches the queue.
    #[test]
    fn a_lapse_fails_the_job_in_flight_and_frees_the_queue() {
        let mut st = State::default();
        let first = park_generic(&mut st);
        let (_j1, r1) = submit(&mut st, keyed("a"), "one");
        let tenure = answered_job(&first)["tenure"].as_str().unwrap().to_string();
        let (j2, _r2) = submit(&mut st, keyed("a"), "two");
        lapse_owner(&mut st, &tenure);
        let outcome = std::iter::from_fn(|| r1.try_recv().ok())
            .find_map(|event| match event {
                DispatchEvent::Outcome(Outcome::Failed(message)) => Some(message),
                DispatchEvent::Note(_)
                | DispatchEvent::Outcome(_)
                | DispatchEvent::SubRun { .. } => None,
            })
            .expect("the in-flight job failed");
        assert!(outcome.contains("lease"), "{outcome}");
        assert!(st.owners.is_empty() && st.by_key.is_empty());
        assert!(matches!(st.jobs[&j2].phase, Phase::Pending { .. }));
        // The owner's own late poll is refused rather than parked.
        let (reply, _rx) = mpsc::channel();
        let poll = ParkedPoll {
            machine: None,
            id: 99,
            required: keyed("a"),
            lineage: Vec::new(),
            matchable_until: Instant::now() + Duration::from_secs(60),
            reply,
            tenure: Some(tenure.clone()),
        };
        assert!(owner_poll(&mut st, &tenure, poll).is_err());
    }

    fn failure(events: &mpsc::Receiver<DispatchEvent>) -> Option<String> {
        std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
            DispatchEvent::Outcome(Outcome::Failed(message)) => Some(message),
            DispatchEvent::Note(_) | DispatchEvent::Outcome(_) | DispatchEvent::SubRun { .. } => {
                None
            }
        })
    }

    /// A runner that gives its key up with a job under way, and is never heard
    /// from again, does not leave that job without a limit. One that goes on
    /// renewing keeps it, however long it takes.
    #[test]
    fn a_job_whose_runner_gave_its_key_up_fails_only_when_the_runner_is_silent() {
        let mut st = State::default();
        let first = park_generic(&mut st);
        let (job, events) = submit(&mut st, keyed("a"), "one");
        let tenure = answered_job(&first)["tenure"].as_str().unwrap().to_string();
        let (next, _r) = submit(&mut st, keyed("a"), "two");
        let start = Instant::now();
        let second = Duration::from_secs(1);
        give_up(&mut st, &tenure, start);
        assert!(st.owners.is_empty(), "the key is free at once");
        assert!(matches!(st.jobs[&next].phase, Phase::Pending { .. }));

        let mut heard = start;
        for _ in 0..10 {
            heard += lease_ttl() - second;
            sweep(&mut st, heard);
            assert!(renew(&mut st, &tenure, heard), "the job is still its own");
        }
        assert!(inflight(&st, job));
        // Giving up again, as a retried request does, changes nothing.
        give_up(&mut st, &tenure, start);
        sweep(&mut st, heard + lease_ttl());
        assert!(inflight(&st, job));

        sweep(&mut st, heard + lease_ttl() + second);
        let message = failure(&events).expect("the job failed");
        assert!(message.contains("never reported"), "{message}");
        assert!(!st.jobs.contains_key(&job));
        assert!(st.given_up.is_empty());
        assert!(!renew(&mut st, &tenure, heard));
    }

    /// Take the one job there is for a runner that promised to renew, as `poll` does.
    fn take_renewing(st: &mut State, poll: &mpsc::Receiver<PollReply>, now: Instant) -> String {
        let payload = answered_job(poll);
        let reply = reply_job(st, &payload.to_string(), true).unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(reply["job"]["renew"], true);
        let nonce = reply["job"]["nonce"].as_str().unwrap().to_string();
        watch(st, &nonce, now);
        nonce
    }

    /// A machine died with its poll parked, and the job was handed to that poll. It
    /// goes to the next runner, and only that one may report it.
    #[test]
    fn a_job_that_no_runner_accepted_goes_to_the_next_one() {
        for entries in [args(&[("base", "b")]), keyed("a")] {
            let mut st = State::default();
            let now = Instant::now();
            let dead = park_generic(&mut st);
            let (job, events) = submit(&mut st, entries, "one");
            let old = take_renewing(&mut st, &dead, now);
            sweep_silent(&mut st, now + lease_ttl());
            assert!(inflight(&st, job));

            let alive = park_generic(&mut st);
            sweep_silent(&mut st, now + lease_ttl() + Duration::from_secs(1));
            let new = take_renewing(&mut st, &alive, now);
            assert_ne!(old, new);
            assert!(!heard(&mut st, &old, now), "it must not start the job now");
            assert!(heard(&mut st, &new, now));
            assert!(inflight(&st, job));
            assert_eq!(failure(&events), None);
        }
    }

    /// A machine died with a job under way: the job fails, and is not run again.
    #[test]
    fn a_job_fails_when_its_runner_falls_silent_and_not_before() {
        let mut st = State::default();
        let start = Instant::now();
        let first = park_generic(&mut st);
        let (job, events) = submit(&mut st, args(&[("base", "b")]), "one");
        let nonce = take_renewing(&mut st, &first, start);
        let second = Duration::from_secs(1);
        let mut now = start;
        for _ in 0..10 {
            assert!(heard(&mut st, &nonce, now));
            now += job_silence() - second;
            sweep_silent(&mut st, now);
            assert!(inflight(&st, job));
        }
        let next = park_generic(&mut st);
        sweep_silent(&mut st, now + second + second);
        let message = failure(&events).expect("the job failed");
        assert!(message.contains("a retry runs it again"), "{message}");
        assert!(!st.jobs.contains_key(&job));
        assert!(next.try_recv().is_err(), "nobody else got it");
        assert!(!heard(&mut st, &nonce, now), "it must stop");
        assert!(st.watched.is_empty());
    }

    /// A machine died while it started the container of a new instance. The long
    /// first lease does not hold the job, nor those that wait for the instance.
    /// Once the instance renews its lease, only that says whether it is there.
    #[test]
    fn an_instance_whose_machine_dies_at_its_start_is_given_up_early() {
        for renews in [false, true] {
            let mut st = State::default();
            let now = Instant::now();
            let first = park_generic(&mut st);
            let (job, events) = submit(&mut st, keyed("a"), "one");
            let nonce = take_renewing(&mut st, &first, now);
            assert!(heard(&mut st, &nonce, now));
            let tenure = st.jobs[&job].tenure.clone().expect("a keyed job");
            if renews {
                assert!(renew(&mut st, &tenure, now));
            }
            let (behind, _behind_events) = submit(&mut st, keyed("a"), "two");
            let next = park_generic(&mut st);

            sweep_silent(&mut st, now + job_silence());
            assert!(st.jobs.contains_key(&job), "not before");
            sweep_silent(&mut st, now + job_silence() + Duration::from_secs(1));
            assert_eq!(st.jobs.contains_key(&job), renews);
            assert_eq!(inflight(&st, behind), !renews);
            assert_eq!(next.try_recv().is_ok(), !renews);
            match failure(&events) {
                Some(message) => assert!(message.contains("stopped renewing"), "{message}"),
                None => assert!(renews),
            }
        }
    }

    fn of_call(st: &mut State, id: u64, call: &Arc<Call>) {
        st.jobs.get_mut(&id).expect("job present").call = Some(Arc::clone(call));
    }

    fn was_cancelled(events: &mpsc::Receiver<DispatchEvent>) -> bool {
        events
            .try_iter()
            .any(|event| matches!(event, DispatchEvent::Outcome(Outcome::Cancelled)))
    }

    /// Every job of a cancelled call goes, wherever it stands, and no other. The
    /// runner of the running one is told so.
    #[test]
    fn cancelling_a_call_ends_its_jobs_and_no_others() {
        let mut st = State::default();
        let now = Instant::now();
        let keys = ["key".to_string()];
        let call = Call::new(&keys, None);

        let poll = park_generic(&mut st);
        let (running, running_events) = submit(&mut st, args(&[("base", "b")]), "running");
        let nonce = take_renewing(&mut st, &poll, now);
        // An instance busy for someone else, with a job of the call and one of
        // another's behind it.
        let poll = park_generic(&mut st);
        let (busy, _busy_events) = submit(&mut st, keyed("a"), "busy");
        let _ = answered_job(&poll);
        let (queued, queued_events) = submit(&mut st, keyed("a"), "queued");
        let (behind, behind_events) = submit(&mut st, keyed("a"), "behind");
        let (pending, pending_events) = submit(&mut st, args(&[("base", "c")]), "pending");
        for id in [running, queued, pending] {
            of_call(&mut st, id, &call);
        }
        let other = Call::new(&keys, None);
        of_call(&mut st, behind, &other);

        let outcome = cancel_in(&mut st, &call, &keys, now);
        assert_eq!(outcome, CancelOutcome::Cancelled);
        for events in [&running_events, &queued_events, &pending_events] {
            assert!(was_cancelled(events));
        }
        assert!(!was_cancelled(&behind_events));
        let mut left: Vec<u64> = st.jobs.keys().copied().collect();
        left.sort_unstable();
        assert_eq!(left, [busy, behind]);
        let tenure = st.by_key.values().next().expect("an owner").clone();
        assert_eq!(st.owners[&tenure].queue, [behind]);

        assert!(!heard(&mut st, &nonce, now));
        assert_eq!(gone(&st, &nonce).message(), caos_world::JOB_CANCELLED);
        assert_ne!(gone(&st, "other").message(), caos_world::JOB_CANCELLED);
    }

    /// What cannot be stopped is not half stopped: the call goes on whole.
    #[test]
    fn a_call_with_a_job_that_cannot_be_stopped_goes_on() {
        let now = Instant::now();
        let keys = ["key".to_string()];
        for expected in [
            CancelOutcome::HostJob,
            CancelOutcome::Instance,
            CancelOutcome::RunnerNotListening,
        ] {
            let mut st = State::default();
            let call = Call::new(&keys, None);
            let poll = park_generic(&mut st);
            let entries = match expected {
                CancelOutcome::Instance => keyed("a"),
                CancelOutcome::Cancelled
                | CancelOutcome::Ended
                | CancelOutcome::Unknown
                | CancelOutcome::Elsewhere
                | CancelOutcome::NotYours
                | CancelOutcome::Shared
                | CancelOutcome::HostJob
                | CancelOutcome::RunnerNotListening => args(&[("base", "b")]),
            };
            let (job, _events) = submit(&mut st, entries, "one");
            if expected == CancelOutcome::RunnerNotListening {
                let _ = answered_job(&poll);
            } else {
                take_renewing(&mut st, &poll, now);
            }
            if expected == CancelOutcome::HostJob {
                st.jobs.get_mut(&job).expect("job present").allow_generic = false;
            }
            let (waiting, waiting_events) = submit(&mut st, args(&[("base", "c")]), "two");
            of_call(&mut st, job, &call);
            of_call(&mut st, waiting, &call);
            assert_eq!(cancel_in(&mut st, &call, &keys, now), expected);
            assert!(!call.is_cancelled());
            assert_eq!(st.jobs.len(), 2);
            assert!(!was_cancelled(&waiting_events));
        }
    }

    /// A cancelled call starts nothing more, also not what a step of it that
    /// was already under way asks for afterwards.
    #[test]
    fn a_cancelled_call_dispatches_nothing() {
        let keys = ["key".to_string()];
        let call = Call::new(&keys, None);
        assert_eq!(cancel(&call, &keys), CancelOutcome::Cancelled);
        let request = RequestMeta {
            call: Some(call),
            ..RequestMeta::default()
        };
        let entries = args(&[("base", "cancelled-call")]);
        let error = dispatch(
            "tree",
            entries,
            "image",
            Vec::new(),
            request,
            |_| Ok(()),
            |_| (),
        );
        assert_eq!(error.unwrap_err().status(), 499);
    }

    /// A runner from before `renews` is not held to anything.
    #[test]
    fn a_runner_that_promised_nothing_may_be_silent() {
        let mut st = State::default();
        let first = park_generic(&mut st);
        let (job, _events) = submit(&mut st, args(&[("base", "b")]), "one");
        let payload = answered_job(&first).to_string();
        let reply = reply_job(&mut st, &payload, false).unwrap();
        assert!(!String::from_utf8(reply).unwrap().contains("renew"));
        sweep_silent(&mut st, Instant::now() + job_silence() * 100);
        assert!(inflight(&st, job));
    }

    /// The limit is for the job as that runner had it: not for one that was
    /// requeued and runs elsewhere, nor for the key's next owner.
    #[test]
    fn a_given_up_job_that_was_requeued_has_no_limit_from_before() {
        let mut st = State::default();
        let first = park_generic(&mut st);
        let (job, events) = submit(&mut st, keyed("a"), "one");
        let tenure = answered_job(&first)["tenure"].as_str().unwrap().to_string();
        let start = Instant::now();
        give_up(&mut st, &tenure, start);
        st.jobs.get_mut(&job).expect("job present").tenure = None;
        requeue(&mut st, job, None);
        let second = park_generic(&mut st);
        offer_job(&mut st, job);
        let now_owns = answered_job(&second)["tenure"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(now_owns, tenure);
        assert!(!renew(&mut st, &tenure, start));
        // Past the old limit, within the new owner's first lease.
        sweep(&mut st, start + lease_ttl() + Duration::from_secs(1));
        assert!(inflight(&st, job) && failure(&events).is_none());
        assert!(st.given_up.is_empty());
    }

    /// Eviction ends a parked owner's ownership, and it is only ever chosen
    /// while its queue is empty. A job nothing can serve kicks it, as it would
    /// any warm runner.
    #[test]
    fn eviction_releases_a_parked_owner() {
        let mut st = State::default();
        let first = park_generic(&mut st);
        let (j1, _r1) = submit(&mut st, keyed("a"), "one");
        let tenure = answered_job(&first)["tenure"].as_str().unwrap().to_string();
        st.jobs.remove(&j1);
        settle_owner(&mut st, &tenure, true);
        let (parked, rx) = owner_polls(&mut st, &tenure);
        assert!(parked);
        // A job for another image: no poll matches, the owner's lineage does.
        let (_other, _r) = submit(&mut st, args(&[("base", "other")]), "other");
        assert!(matches!(rx.try_recv(), Ok(PollReply::Exit)));
        assert!(st.owners.is_empty() && st.by_key.is_empty());
    }

    /// A nix-runner owner, the way `caos next` polls: `required-nix` is its
    /// lineage, so only a job that asks for that host can evict it.
    fn nix_job(instance: &str) -> ArgTree {
        args(&[
            ("base", "image"),
            ("affinity", instance),
            ("required-nix", "true"),
        ])
    }

    fn nix_owner_polls(
        st: &mut State,
        tenure: &str,
        instance: &str,
    ) -> (bool, mpsc::Receiver<PollReply>) {
        let (reply, rx) = mpsc::channel();
        let id = st.next_id;
        st.next_id += 1;
        let poll = ParkedPoll {
            machine: None,
            id,
            required: nix_job(instance),
            lineage: vec![args(&[("required-nix", "true")])],
            matchable_until: Instant::now() + Duration::from_secs(60),
            reply,
            tenure: Some(tenure.to_string()),
        };
        let Ok(parked) = owner_poll(st, tenure, poll) else {
            panic!("the tenure is not live");
        };
        (parked, rx)
    }

    /// An owner that is busy when a job for another instance is enqueued has
    /// nobody parked to evict. When it finishes and parks, it leaves for that
    /// job instead of holding its slot against it (a nix runner's slots all
    /// held by idle test stacks while a job waited 2000 s).
    #[test]
    fn an_owner_that_parks_is_evicted_for_a_waiting_job() {
        let mut st = State::default();
        let (reply, runner) = mpsc::channel();
        let id = st.next_id;
        st.next_id += 1;
        st.parked.push(ParkedPoll {
            machine: None,
            id,
            required: args(&[("required-nix", "true")]),
            lineage: Vec::new(),
            matchable_until: Instant::now() + Duration::from_secs(60),
            reply,
            tenure: None,
        });
        let (j1, _r1) = submit(&mut st, nix_job("tree-a"), "a");
        let tenure = answered_job(&runner)["tenure"]
            .as_str()
            .unwrap()
            .to_string();
        // Tree A's stack is busy; the job for tree B has no one to evict.
        let (jb, _rb) = submit(&mut st, nix_job("tree-b"), "b");
        assert!(matches!(st.jobs[&jb].phase, Phase::Pending { .. }));
        st.jobs.remove(&j1);
        settle_owner(&mut st, &tenure, true);
        let (parked, rx) = nix_owner_polls(&mut st, &tenure, "tree-a");
        assert!(!parked);
        assert!(matches!(rx.try_recv(), Ok(PollReply::Exit)));
        assert!(st.owners.is_empty() && st.by_key.is_empty());
    }

    /// One waiting job is one eviction: the owner that leaves does so slowly,
    /// and a second owner parking meanwhile stays.
    #[test]
    fn one_waiting_job_evicts_one_owner() {
        let mut st = State::default();
        let mut tenures = Vec::new();
        for instance in ["a", "b"] {
            let (reply, runner) = mpsc::channel();
            let id = st.next_id;
            st.next_id += 1;
            st.parked.push(ParkedPoll {
                machine: None,
                id,
                required: args(&[("required-nix", "true")]),
                lineage: Vec::new(),
                matchable_until: Instant::now() + Duration::from_secs(60),
                reply,
                tenure: None,
            });
            let (j, _r) = submit(&mut st, nix_job(instance), instance);
            tenures.push((
                instance,
                answered_job(&runner)["tenure"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                j,
            ));
        }
        let (_jc, _rc) = submit(&mut st, nix_job("tree-c"), "c");
        let mut exits = 0;
        for (instance, tenure, j) in tenures {
            st.jobs.remove(&j);
            settle_owner(&mut st, &tenure, true);
            let (_parked, rx) = nix_owner_polls(&mut st, &tenure, instance);
            exits += usize::from(matches!(rx.try_recv(), Ok(PollReply::Exit)));
        }
        assert_eq!(exits, 1);
        assert_eq!(st.owners.len(), 1);
    }

    /// Two instances are two keys with two owners, never one's queue for the
    /// other's.
    #[test]
    fn keys_are_independent() {
        let mut st = State::default();
        let first = park_generic(&mut st);
        let second = park_generic(&mut st);
        let (_j1, _r1) = submit(&mut st, keyed("a"), "a1");
        let (_j2, _r2) = submit(&mut st, keyed("b"), "b1");
        let a = answered_job(&second);
        let b = answered_job(&first);
        assert_ne!(a["tenure"], b["tenure"]);
        assert_eq!(st.owners.len(), 2);
    }

    #[test]
    fn host_job_blocks_generic_polls_never_evicts_warm_or_owner_and_survives_requeue() {
        let mut st = State::default();
        let host_base = "host://darwin-arm64/xcode";
        let host_entries = args(&[("base", host_base)]);

        // Park a generic Linux runnerd (`required: {}`) and a warm Linux container (`lineage: [{}]`).
        let generic_rx = park_generic(&mut st);
        let (warm_tx, warm_rx) = mpsc::channel();
        let warm_id = st.next_id;
        st.next_id += 1;
        st.parked.push(ParkedPoll {
            machine: None,
            id: warm_id,
            required: args(&[("base", "linux-img")]),
            lineage: vec![ArgTree::new()],
            matchable_until: Instant::now() + Duration::from_secs(60),
            reply: warm_tx,
            tenure: None,
        });

        let (events, _rx) = mpsc::channel();
        let job_id = st.next_id;
        st.next_id += 1;
        let nonce = format!("nonce-{job_id}");
        st.by_nonce.insert(nonce.clone(), job_id);
        st.jobs.insert(
            job_id,
            Job {
                arg_tree: "a".repeat(40),
                image_ref: host_base.to_string(),
                arg_entries: host_entries.clone(),
                allow_generic: false,
                secrets: Vec::new(),
                nonce,
                phase: Phase::Pending {
                    deadline: Instant::now() + Duration::from_secs(60),
                    defer_generic_until: None,
                },
                enqueued: Instant::now(),
                priority: 0,
                clients: Vec::new(),
                since: Instant::now(),
                probe: false,
                reader_digests: Vec::new(),
                started: false,
                events,
                key: None,
                tenure: None,
                kicked: false,
                machine: None,
                call: None,
            },
        );
        offer_job(&mut st, job_id);

        // Neither generic Linux poll claims nor warm Linux container is kicked.
        assert!(generic_rx.try_recv().is_err());
        assert!(warm_rx.try_recv().is_err());
        assert_eq!(best_pending(&st, &ArgTree::new()), None);

        // A busy Linux affinity owner parking later must NOT be evicted by the waiting host job.
        let owner_runner = park_generic(&mut st);
        let (owner_job, _orx) = submit(&mut st, keyed("inst-1"), "owner-job");
        let tenure = answered_job(&owner_runner)["tenure"]
            .as_str()
            .unwrap()
            .to_string();
        st.jobs.remove(&owner_job);
        settle_owner(&mut st, &tenure, true);
        let (owner_parked, owner_rx) = owner_polls(&mut st, &tenure);
        assert!(
            owner_parked,
            "Linux affinity owner must park rather than get evicted for a host:// job"
        );
        assert!(owner_rx.try_recv().is_err());

        // Matching macOS host runner (`required: {"base": oid(host_base)}`) claims it.
        let host_required = args(&[("base", host_base)]);
        assert_eq!(best_pending(&st, &host_required), Some(job_id));
        let (host_tx, host_rx) = mpsc::channel();
        claim(&mut st, job_id, &host_tx, None);
        assert!(host_rx.try_recv().is_ok());

        // Requeue without defer_generic_until still preserves `allow_generic = false`.
        requeue(&mut st, job_id, None);
        assert!(!st.jobs[&job_id].allow_generic);
        assert!(generic_rx.try_recv().is_err());
        assert!(warm_rx.try_recv().is_err());
        assert_eq!(best_pending(&st, &ArgTree::new()), None);
        assert_eq!(best_pending(&st, &host_required), Some(job_id));

        // Past deadline boundary, best_pending never hands out an expired job.
        st.jobs.get_mut(&job_id).unwrap().phase = Phase::Pending {
            deadline: Instant::now() - Duration::from_millis(1),
            defer_generic_until: None,
        };
        assert_eq!(best_pending(&st, &host_required), None);
    }

    #[test]
    fn pools_counts_cold_warm_nix_host_and_repoll_grace_one_for_one() {
        let mut st = State::default();
        let now = Instant::now();

        // 2 cold Linux polls + 1 warm Linux container poll (non-empty lineage) = 3 idle Linux slots.
        let _cold1 = park_generic(&mut st);
        let _cold2 = park_generic(&mut st);
        let (wtx, _wrx) = mpsc::channel();
        st.parked.push(ParkedPoll {
            machine: None,
            id: 9001,
            required: args(&[("base", "docker://warm-image")]),
            lineage: vec![ArgTree::new()],
            matchable_until: now + Duration::from_secs(60),
            reply: wtx,
            tenure: None,
        });

        // 1 Nix builder poll (via lineage).
        let nix_oid = pool_oid(caos_world::REQUIRED_NIX_VALUE);
        let xcode_oid = pool_oid("host://darwin-arm64/xcode");
        let (ntx, _nrx) = mpsc::channel();
        st.parked.push(ParkedPoll {
            machine: None,
            id: 9002,
            required: args(&[("base", &"f".repeat(40))]),
            lineage: vec![args(&[(caos_world::REQUIRED_NIX_ARG, &nix_oid)])],
            matchable_until: now + Duration::from_secs(60),
            reply: ntx,
            tenure: None,
        });

        // 1 parked Mac Mini xcode poll + 1 1-for-1 repoll_grace token for iphone-paired.
        let (mtx, _mrx) = mpsc::channel();
        st.parked.push(ParkedPoll {
            machine: None,
            id: 9003,
            required: args(&[("base", &xcode_oid)]),
            lineage: Vec::new(),
            matchable_until: now + Duration::from_secs(60),
            reply: mtx,
            tenure: None,
        });
        push_repoll_grace(
            &mut st,
            "host://darwin-arm64/iphone-paired".to_string(),
            now,
        );

        // 1 Inflight Linux job, 1 Pending xcode job, and 1 expired Pending xcode job (ignored).
        let (jtx1, _jrx1) = mpsc::channel();
        st.jobs.insert(
            7001,
            Job {
                arg_tree: "a".repeat(40),
                image_ref: "docker://img".to_string(),
                arg_entries: ArgTree::new(),
                allow_generic: true,
                secrets: Vec::new(),
                nonce: "1".repeat(32),
                phase: Phase::Inflight,
                enqueued: now,
                priority: 0,
                clients: Vec::new(),
                since: now,
                probe: false,
                reader_digests: Vec::new(),
                started: false,
                events: jtx1,
                key: None,
                tenure: None,
                kicked: false,
                machine: None,
                call: None,
            },
        );
        let (jtx2, _jrx2) = mpsc::channel();
        st.jobs.insert(
            7002,
            Job {
                arg_tree: "b".repeat(40),
                image_ref: "host://darwin-arm64/xcode".to_string(),
                arg_entries: args(&[("base", "host://darwin-arm64/xcode")]),
                allow_generic: false,
                secrets: Vec::new(),
                nonce: "2".repeat(32),
                phase: Phase::Pending {
                    deadline: now + Duration::from_secs(30),
                    defer_generic_until: None,
                },
                enqueued: now,
                priority: 0,
                clients: Vec::new(),
                since: now,
                probe: false,
                reader_digests: Vec::new(),
                started: false,
                events: jtx2,
                key: None,
                tenure: None,
                kicked: false,
                machine: None,
                call: None,
            },
        );
        let (jtx3, _jrx3) = mpsc::channel();
        st.jobs.insert(
            7003,
            Job {
                arg_tree: "c".repeat(40),
                image_ref: "host://darwin-arm64/xcode".to_string(),
                arg_entries: args(&[("base", "host://darwin-arm64/xcode")]),
                allow_generic: false,
                secrets: Vec::new(),
                nonce: "3".repeat(32),
                phase: Phase::Pending {
                    deadline: now - Duration::from_millis(1),
                    defer_generic_until: None,
                },
                enqueued: now,
                priority: 0,
                clients: Vec::new(),
                since: now,
                probe: false,
                reader_digests: Vec::new(),
                started: false,
                events: jtx3,
                key: None,
                tenure: None,
                kicked: false,
                machine: None,
                call: None,
            },
        );

        let snap = pools_from_state(&st, now);
        let arr = snap["pools"].as_array().unwrap();
        assert_eq!(arr.len(), 4);
        assert_eq!(
            arr[0],
            serde_json::json!({"pool": "linux", "platform": "linux", "idle_slots": 3, "busy_slots": 1, "queued_jobs": 0, "queued_by_priority": {"high": 0, "normal": 0, "low": 0}, "total_slots": 4})
        );
        assert_eq!(
            arr[1],
            serde_json::json!({"pool": "linux-nix", "platform": "linux", "idle_slots": 1, "busy_slots": 0, "queued_jobs": 0, "queued_by_priority": {"high": 0, "normal": 0, "low": 0}, "total_slots": 1})
        );
        assert_eq!(
            arr[2],
            serde_json::json!({"pool": "host://darwin-arm64/iphone-paired", "platform": "iphone", "idle_slots": 1, "busy_slots": 0, "queued_jobs": 0, "queued_by_priority": {"high": 0, "normal": 0, "low": 0}, "total_slots": 1})
        );
        assert_eq!(
            arr[3],
            serde_json::json!({"pool": "host://darwin-arm64/xcode", "platform": "macos", "idle_slots": 1, "busy_slots": 0, "queued_jobs": 1, "queued_by_priority": {"high": 0, "normal": 1, "low": 0}, "total_slots": 1})
        );

        // Consuming repoll_grace pairs 1-for-1 when the runner re-polls.
        consume_repoll_grace(&mut st, "host://darwin-arm64/iphone-paired", now);
        let snap2 = pools_from_state(&st, now);
        assert_eq!(snap2["pools"].as_array().unwrap().len(), 3);

        // Unkeyed host:// Inflight jobs expire at host_inflight_timeout while Linux jobs never do.
        let (htx, _hrx) = mpsc::channel();
        let host_inflight = Job {
            arg_tree: "d".repeat(40),
            image_ref: "host://darwin-arm64/xcode".to_string(),
            arg_entries: args(&[("base", "host://darwin-arm64/xcode")]),
            allow_generic: false,
            secrets: Vec::new(),
            nonce: "4".repeat(32),
            phase: Phase::Inflight,
            enqueued: now,
            priority: 0,
            clients: Vec::new(),
            since: now,
            probe: false,
            reader_digests: Vec::new(),
            started: false,
            events: htx,
            key: None,
            tenure: None,
            kicked: false,
            machine: None,
            call: None,
        };
        let limit = Duration::from_secs(2100);
        assert!(!host_job_inflight_expired(
            &host_inflight,
            now + Duration::from_secs(2099),
            limit
        ));
        assert!(host_job_inflight_expired(
            &host_inflight,
            now + limit,
            limit
        ));
        assert!(!host_job_inflight_expired(
            &st.jobs[&7001],
            now + Duration::from_secs(99999),
            limit
        ));
    }

    #[test]
    fn empty_host_pool_fast_fails_even_with_parked_generic_linux_runner() {
        let mut st = State::default();
        let _linux = park_generic(&mut st);
        let now = Instant::now();
        let grace = Duration::from_secs(30);
        let xcode_profile = "host://darwin-arm64/xcode";
        let xcode_oid = pool_oid(xcode_profile);
        let (tx, _rx) = mpsc::channel();
        let id = st.next_id;
        st.next_id += 1;
        st.jobs.insert(
            id,
            Job {
                arg_tree: "a".repeat(40),
                image_ref: xcode_profile.to_string(),
                arg_entries: args(&[("base", &xcode_oid)]),
                allow_generic: false,
                secrets: vec![],
                nonce: new_nonce(id),
                phase: Phase::Pending {
                    deadline: now + Duration::from_secs(3600),
                    defer_generic_until: None,
                },
                enqueued: now - Duration::from_secs(40),
                priority: 0,
                clients: Vec::new(),
                since: now - Duration::from_secs(35),
                probe: false,
                reader_digests: Vec::new(),
                started: false,
                events: tx,
                key: None,
                tenure: None,
                kicked: false,
                machine: None,
                call: None,
            },
        );
        // Parked generic Linux runner (required: {}) must NOT count as capacity for host://.
        assert!(empty_host_pool_expired(&st, &st.jobs[&id], now, grace));
        // Zero grace disables fast-fail.
        assert!(!empty_host_pool_expired(
            &st,
            &st.jobs[&id],
            now,
            Duration::ZERO
        ));
        // Unexpired repoll_grace keeps the pool alive.
        push_repoll_grace(&mut st, xcode_profile.to_string(), now);
        assert!(!empty_host_pool_expired(&st, &st.jobs[&id], now, grace));
        st.repoll_grace.clear();
        // Busy host pool (another Inflight job on same image_ref) must NOT fast-fail.
        let (tx2, _rx2) = mpsc::channel();
        let busy_id = st.next_id;
        st.next_id += 1;
        st.jobs.insert(
            busy_id,
            Job {
                arg_tree: "b".repeat(40),
                image_ref: xcode_profile.to_string(),
                arg_entries: args(&[("base", &xcode_oid)]),
                allow_generic: false,
                secrets: vec![],
                nonce: new_nonce(busy_id),
                phase: Phase::Inflight,
                enqueued: now - Duration::from_secs(10),
                priority: 0,
                clients: Vec::new(),
                since: now - Duration::from_secs(10),
                probe: false,
                reader_digests: Vec::new(),
                started: false,
                events: tx2,
                key: None,
                tenure: None,
                kicked: false,
                machine: None,
                call: None,
            },
        );
        assert!(!empty_host_pool_expired(&st, &st.jobs[&id], now, grace));
        st.jobs.remove(&busy_id);
        // Requeued job with recent `since` (even if original `enqueued` is old) gets a fresh grace window.
        st.jobs.get_mut(&id).unwrap().since = now - Duration::from_secs(5);
        assert!(!empty_host_pool_expired(&st, &st.jobs[&id], now, grace));
        // Linux generic job (allow_generic == true) is never affected.
        st.jobs.get_mut(&id).unwrap().since = now - Duration::from_secs(35);
        st.jobs.get_mut(&id).unwrap().allow_generic = true;
        assert!(!empty_host_pool_expired(&st, &st.jobs[&id], now, grace));
    }

    fn mac_job(profile: &str, image: &str, phase: Phase, now: Instant) -> Job {
        let arg_entries = args(&[(REQUIRED_MAC_ARG, &pool_oid(profile))]);
        Job {
            arg_tree: "a".repeat(40),
            image_ref: image.to_string(),
            allow_generic: allows_generic(image, &arg_entries),
            arg_entries,
            secrets: Vec::new(),
            nonce: "1".repeat(32),
            phase,
            enqueued: now - Duration::from_secs(40),
            priority: 0,
            clients: Vec::new(),
            since: now - Duration::from_secs(35),
            probe: false,
            reader_digests: Vec::new(),
            started: false,
            events: mpsc::channel().0,
            key: None,
            tenure: None,
            kicked: false,
            machine: None,
            call: None,
        }
    }

    fn pending(now: Instant) -> Phase {
        Phase::Pending {
            deadline: now + Duration::from_secs(3600),
            defer_generic_until: None,
        }
    }

    fn native_image() -> String {
        format!("native@sha256:{}", "a".repeat(64))
    }

    #[test]
    fn pools_classify_required_mac_polls_and_jobs() {
        let mut st = State::default();
        let now = Instant::now();
        let base = pool_oid("docker://unforged@sha256:0");
        for (id, profile) in [
            "darwin-arm64/xcode",
            "darwin-arm64/iphone-paired",
            "darwin-arm64/nope",
        ]
        .into_iter()
        .enumerate()
        {
            st.parked.push(ParkedPoll {
                machine: None,
                id: id as u64,
                required: args(&[("base", &base), (REQUIRED_MAC_ARG, &pool_oid(profile))]),
                lineage: Vec::new(),
                matchable_until: now + Duration::from_secs(60),
                reply: mpsc::channel().0,
                tenure: None,
            });
        }
        let image = native_image();
        st.jobs.insert(
            1,
            mac_job("darwin-arm64/xcode", &image, Phase::Inflight, now),
        );
        st.jobs.insert(
            2,
            mac_job("darwin-arm64/iphone-paired", &image, pending(now), now),
        );

        let snap = pools_from_state(&st, now);
        let summary: Vec<_> = snap["pools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p["pool"].as_str().unwrap(),
                    p["platform"].as_str().unwrap(),
                    p["idle_slots"].as_u64().unwrap(),
                    p["busy_slots"].as_u64().unwrap(),
                    p["queued_jobs"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("host://darwin-arm64/iphone-paired", "iphone", 1, 0, 1),
                ("host://darwin-arm64/xcode", "macos", 1, 1, 0),
                ("host://unknown", "linux", 1, 0, 0),
            ]
        );
    }

    #[test]
    fn native_runners_are_no_container_slots() {
        let mut st = State::default();
        let now = Instant::now();
        let _container = park_generic(&mut st);
        let base = pool_oid("docker://unforged@sha256:0");
        for (id, tenure) in [(9001, None), (9002, Some("t".to_string()))] {
            st.parked.push(ParkedPoll {
                machine: None,
                id,
                required: args(&[("base", &base), ("affinity", &pool_oid("ec2-1"))]),
                lineage: Vec::new(),
                matchable_until: now + Duration::from_secs(60),
                reply: mpsc::channel().0,
                tenure,
            });
        }
        let mut job = mac_job("darwin-arm64/xcode", &native_image(), pending(now), now);
        job.arg_entries = args(&[("base", &base)]);
        st.jobs.insert(1, job);

        let snap = pools_from_state(&st, now);
        let count = |pool: &str, what: &str| {
            let pools = snap["pools"].as_array().unwrap();
            let pool = pools.iter().find(|p| p["pool"] == pool).unwrap();
            pool[what].as_u64().unwrap()
        };
        assert_eq!(count("linux", "idle_slots"), 1);
        assert_eq!(count("linux", "queued_jobs"), 0);
        assert_eq!(count("native", "idle_slots"), 2);
        assert_eq!(count("native", "queued_jobs"), 1);
    }

    #[test]
    fn required_mac_jobs_never_allow_generic_runners() {
        let entries = args(&[(REQUIRED_MAC_ARG, &pool_oid("darwin-arm64/xcode"))]);
        assert!(!allows_generic(&native_image(), &entries));
        assert!(!allows_generic(
            "host://darwin-arm64/xcode",
            &ArgTree::new()
        ));
        assert!(allows_generic(&native_image(), &ArgTree::new()));
    }

    #[test]
    fn dynamically_observed_host_profile_resolves_required_mac() {
        let mut st = State::default();
        let entries = args(&[(REQUIRED_MAC_ARG, &pool_oid("darwin-arm64/custom"))]);
        assert_eq!(lookup_mac_pool(&st, &entries), None);
        let pool = "host://darwin-arm64/custom";
        st.known_host_oids.insert(pool_oid(pool), pool.to_string());
        assert_eq!(lookup_mac_pool(&st, &entries).as_deref(), Some(pool));
    }

    #[test]
    fn required_mac_capacity_and_repoll_grace_are_per_profile() {
        let mut st = State::default();
        let now = Instant::now();
        let grace = Duration::from_secs(30);
        let image = native_image();
        st.jobs
            .insert(1, mac_job("darwin-arm64/xcode", &image, pending(now), now));
        let expired = |st: &State| empty_host_pool_expired(st, &st.jobs[&1], now, grace);
        assert!(expired(&st));

        // A busy gui job on the same binary is not xcode capacity.
        st.jobs
            .insert(2, mac_job("darwin-arm64/gui", &image, Phase::Inflight, now));
        assert!(expired(&st));
        st.jobs.insert(
            3,
            mac_job("darwin-arm64/xcode", &image, Phase::Inflight, now),
        );
        assert!(!expired(&st));
        st.jobs.remove(&3);

        push_repoll_grace(&mut st, "host://darwin-arm64/gui".to_string(), now);
        assert!(expired(&st));
        push_repoll_grace(&mut st, "host://darwin-arm64/xcode".to_string(), now);
        assert!(!expired(&st));
    }

    #[test]
    fn required_mac_outage_errors_name_the_host_pool() {
        let st = State::default();
        let now = Instant::now();
        let job = mac_job("darwin-arm64/xcode", &native_image(), pending(now), now);
        let pool = "host://darwin-arm64/xcode";
        for (error, status) in [
            (pending_deadline_error(&st, &job), 503),
            (
                empty_host_pool_error(&st, &job, Duration::from_secs(30)),
                503,
            ),
            (host_runner_lost_error(&st, &job), 504),
        ] {
            assert_eq!(error.status(), status);
            assert!(error.message().contains(pool), "{}", error.message());
            assert!(!error.message().contains("native@"), "{}", error.message());
        }
    }

    #[test]
    fn a_refused_job_says_whether_a_runner_ever_took_it() {
        let st = State::default();
        let now = Instant::now();
        let mut job = mac_job("darwin-arm64/xcode", &native_image(), pending(now), now);
        for (started, note) in [
            (false, "; the job never started"),
            (true, "; a runner took the job before and put it back"),
        ] {
            job.started = started;
            for error in [
                pending_deadline_error(&st, &job),
                empty_host_pool_error(&st, &job, Duration::from_secs(30)),
            ] {
                assert!(error.message().ends_with(note), "{}", error.message());
            }
        }
    }

    // ---- priority ----

    /// Mark job `id` as already enqueued `age` ago, with `priority`, so a test
    /// can build a backlog without sleeping.
    fn set_priority(st: &mut State, id: u64, priority: i32, age: Duration) {
        let job = st.jobs.get_mut(&id).expect("job present");
        job.priority = priority;
        job.enqueued = Instant::now() - age;
    }

    /// A pending job with no parked runner to take it: it stays pending.
    fn pend(st: &mut State, tag: &str, priority: i32, age: Duration) -> u64 {
        let (id, rx) = submit(st, args(&[("base", "image"), ("tag", tag)]), tag);
        std::mem::forget(rx);
        set_priority(st, id, priority, age);
        id
    }

    fn payload_req(rx: &mpsc::Receiver<PollReply>) -> String {
        answered_job(rx)["req"].as_str().unwrap().to_string()
    }

    #[test]
    fn higher_priority_is_claimed_first_even_if_enqueued_later() {
        let mut st = State::default();
        let old_normal = pend(&mut st, "old-normal", 0, Duration::from_secs(10));
        let new_urgent = pend(&mut st, "new-urgent", 5, Duration::from_secs(1));
        let required = ArgTree::new();
        assert_eq!(best_pending(&st, &required), Some(new_urgent));
        st.jobs.remove(&new_urgent);
        assert_eq!(best_pending(&st, &required), Some(old_normal));
    }

    #[test]
    fn a_poll_that_parks_afterwards_takes_the_urgent_job() {
        let mut st = State::default();
        pend(&mut st, "old-normal", 0, Duration::from_secs(10));
        let urgent = pend(&mut st, "new-urgent", 7, Duration::from_secs(1));
        let (reply, rx) = mpsc::channel();
        let id = best_pending(&st, &ArgTree::new()).expect("a pending job");
        assert_eq!(id, urgent);
        claim(&mut st, id, &reply, None);
        assert_eq!(payload_req(&rx), "new-urgent");
    }

    /// `GET /usage`'s entry for the key with this digest.
    fn usage_for(st: &State, digest: &str) -> serde_json::Value {
        usage_of(st, &[digest.to_string()])["keys"][0].clone()
    }

    /// A job counts for its keys once it is on a runner, is started once however
    /// often it is handed back, and keeps the time of every hold.
    #[test]
    fn usage_counts_a_job_once_and_every_hold_of_it() {
        let mut st = State::default();
        let (id, _events) = submit(&mut st, args(&[("base", "image")]), "job");
        st.jobs.get_mut(&id).unwrap().reader_digests = vec!["owner".to_string()];
        let waiting = usage_for(&st, "owner");
        assert_eq!(waiting["jobs_waiting"], 1);
        assert_eq!(waiting["jobs_started"], 0);

        let hold = |st: &mut State, secs: u64| {
            let _poll = park_generic(st);
            offer_job(st, id);
            let job = st.jobs.get_mut(&id).unwrap();
            assert!(matches!(job.phase, Phase::Inflight));
            job.since -= Duration::from_secs(secs);
        };
        hold(&mut st, 10);
        let running = usage_for(&st, "owner");
        assert_eq!(running["jobs_running"], 1);
        assert_eq!(running["jobs_waiting"], 0);
        assert!(running["runner_seconds"].as_f64().unwrap() >= 10.0);

        requeue(&mut st, id, None);
        assert_eq!(usage_for(&st, "owner")["jobs_waiting"], 1);
        hold(&mut st, 20);
        remove_job(&mut st, id);
        let done = usage_for(&st, "owner");
        assert_eq!(done["jobs_started"], 1);
        assert_eq!(done["jobs_running"], 0);
        let seconds = done["runner_seconds"].as_f64().unwrap();
        assert!((30.0..35.0).contains(&seconds), "{seconds}");
        assert_eq!(usage_for(&st, "somebody else")["jobs_started"], 0);
    }

    /// A job nobody took leaves no trace in the usage of its keys.
    #[test]
    fn usage_ignores_a_job_no_runner_took() {
        let mut st = State::default();
        let (id, _events) = submit(&mut st, args(&[("base", "image")]), "job");
        st.jobs.get_mut(&id).unwrap().reader_digests = vec!["owner".to_string()];
        remove_job(&mut st, id);
        let entry = usage_for(&st, "owner");
        assert_eq!(entry["jobs_started"], 0);
        assert_eq!(entry["runner_seconds"], 0.0);
    }

    #[test]
    fn equal_priority_keeps_fifo() {
        let mut st = State::default();
        let first = pend(&mut st, "first", 3, Duration::from_secs(30));
        let _second = pend(&mut st, "second", 3, Duration::from_secs(20));
        let _third = pend(&mut st, "third", 3, Duration::from_secs(10));
        assert_eq!(best_pending(&st, &ArgTree::new()), Some(first));
    }

    #[test]
    fn aging_lets_an_old_low_priority_job_beat_a_new_high_one() {
        let mut st = State::default();
        // -5 after 20 whole periods is 15, ahead of a fresh 10.
        let old_low = pend(
            &mut st,
            "old-low",
            -5,
            PRIORITY_AGING * 20 + Duration::from_secs(1),
        );
        let new_high = pend(&mut st, "new-high", 10, Duration::ZERO);
        assert_eq!(effective_priority(&st.jobs[&old_low], Instant::now()), 15);
        assert_eq!(best_pending(&st, &ArgTree::new()), Some(old_low));
        // Aging counts whole periods only.
        set_priority(
            &mut st,
            old_low,
            -5,
            PRIORITY_AGING - Duration::from_secs(1),
        );
        assert_eq!(effective_priority(&st.jobs[&old_low], Instant::now()), -5);
        assert_eq!(best_pending(&st, &ArgTree::new()), Some(new_high));
    }

    /// What an owner busy with `running` is handed from its queue, in order,
    /// as `caos next` takes it one job at a time.
    fn served_order(st: &mut State, tenure: &str, running: u64) -> Vec<String> {
        let mut served = Vec::new();
        let mut current = running;
        loop {
            st.jobs.remove(&current);
            settle_owner(st, tenure, true);
            let (parked, rx) = owner_polls(st, tenure);
            if parked {
                return served;
            }
            let req = answered_job(&rx)["req"].as_str().unwrap().to_string();
            current = st
                .jobs
                .iter()
                .find(|(_, job)| job.arg_tree == req)
                .map(|(&id, _)| id)
                .unwrap();
            served.push(req);
        }
    }

    /// An owner busy with a job, and its tenure.
    fn busy_owner(st: &mut State) -> (u64, String) {
        let owner = park_generic(st);
        let (running, rx) = submit(st, keyed("a"), "running");
        std::mem::forget(rx);
        let tenure = answered_job(&owner)["tenure"].as_str().unwrap().to_string();
        (running, tenure)
    }

    fn queue_for(st: &mut State, tag: &str, priority: i32) -> u64 {
        let (id, rx) = submit_with_priority(st, keyed("a"), tag, priority);
        std::mem::forget(rx);
        id
    }

    #[test]
    fn the_owner_serves_its_queue_by_priority_and_in_arrival_order_among_equals() {
        let mut st = State::default();
        let (running, tenure) = busy_owner(&mut st);
        for (tag, priority) in [
            ("normal-1", 0),
            ("low", -3),
            ("urgent", 9),
            ("normal-2", 0),
            ("urgent-2", 9),
        ] {
            queue_for(&mut st, tag, priority);
        }
        assert_eq!(
            served_order(&mut st, &tenure, running),
            ["urgent", "urgent-2", "normal-1", "normal-2", "low"]
        );
    }

    /// The owner's queue is chosen from when a job is handed out, so a job that
    /// has aged past one ahead of it goes first. Neither arrival order nor a
    /// queue sorted at insertion (when the low job was still at -5) would.
    #[test]
    fn aging_reaches_the_owner_queue() {
        let mut st = State::default();
        let (running, tenure) = busy_owner(&mut st);
        queue_for(&mut st, "new-high", 10);
        let old_low = queue_for(&mut st, "old-low", -5);
        set_priority(
            &mut st,
            old_low,
            -5,
            PRIORITY_AGING * 20 + Duration::from_secs(1),
        );
        assert_eq!(
            served_order(&mut st, &tenure, running),
            ["old-low", "new-high"]
        );
    }

    #[test]
    fn a_raise_reaches_the_owner_queue_and_never_lowers() {
        let mut st = State::default();
        let (running, tenure) = busy_owner(&mut st);
        let first = queue_for(&mut st, "first", 0);
        let second = queue_for(&mut st, "second", 0);
        raise_jobs(&mut st, "second", 4);
        assert_eq!(st.jobs[&second].priority, 4);
        // A later, less urgent duplicate lowers nothing.
        raise_jobs(&mut st, "second", 1);
        raise_jobs(&mut st, "first", -50);
        assert_eq!(st.jobs[&second].priority, 4);
        assert_eq!(st.jobs[&first].priority, 0);
        assert_eq!(served_order(&mut st, &tenure, running), ["second", "first"]);
    }

    /// A request at the default priority that joins a low-priority job lifts
    /// it to 0: the max of the two, whichever side of 0 they are on.
    #[test]
    fn a_default_priority_joiner_lifts_a_low_priority_job() {
        let mut st = State::default();
        let low = pend(&mut st, "low", -5, Duration::from_secs(1));
        let other = pend(&mut st, "other", -5, Duration::from_secs(1));
        raise_jobs(&mut st, "low", 0);
        assert_eq!(st.jobs[&low].priority, 0);
        assert_eq!(st.jobs[&other].priority, -5, "only the joined tree's jobs");
    }

    #[test]
    fn a_requested_priority_is_clamped_into_range() {
        assert_eq!(clamp_priority(10_000), MAX_PRIORITY);
        assert_eq!(clamp_priority(-10_000), MIN_PRIORITY);
        assert_eq!(clamp_priority(i64::MIN), MIN_PRIORITY);
        assert_eq!(clamp_priority(7), 7);
    }

    /// A key whose owner goes away is offered again most urgent first, so the
    /// next owner starts with that job.
    #[test]
    fn a_released_queue_is_offered_most_urgent_first() {
        let mut st = State::default();
        let (running, tenure) = busy_owner(&mut st);
        queue_for(&mut st, "normal", 0);
        queue_for(&mut st, "urgent", 9);
        // A runner is waiting when the queue is offered again: it takes the
        // first job offered, and owns the key for the rest.
        let next = park_generic(&mut st);
        st.jobs.remove(&running);
        settle_owner(&mut st, &tenure, false);
        assert_eq!(answered_job(&next)["req"], "urgent");
    }

    #[test]
    fn requeue_keeps_priority_and_original_enqueue_time() {
        let mut st = State::default();
        let id = pend(&mut st, "requeued", 8, Duration::from_secs(120));
        let enqueued = st.jobs[&id].enqueued;
        let (reply, _rx) = mpsc::channel();
        claim(&mut st, id, &reply, None);
        requeue(&mut st, id, None);
        assert!(matches!(st.jobs[&id].phase, Phase::Pending { .. }));
        assert_eq!(st.jobs[&id].priority, 8);
        assert_eq!(st.jobs[&id].enqueued, enqueued);
    }

    #[test]
    fn the_eviction_scan_prefers_the_urgent_waiting_job() {
        let mut st = State::default();
        let (reply, runner) = mpsc::channel();
        let id = st.next_id;
        st.next_id += 1;
        st.parked.push(ParkedPoll {
            machine: None,
            id,
            required: args(&[("required-nix", "true")]),
            lineage: Vec::new(),
            matchable_until: Instant::now() + Duration::from_secs(60),
            reply,
            tenure: None,
        });
        let (j1, _r1) = submit(&mut st, nix_job("tree-a"), "a");
        let tenure = answered_job(&runner)["tenure"]
            .as_str()
            .unwrap()
            .to_string();
        let (old, ro) = submit(&mut st, nix_job("tree-old"), "old");
        let (urgent, ru) = submit(&mut st, nix_job("tree-urgent"), "urgent");
        std::mem::forget((ro, ru));
        set_priority(&mut st, old, 0, Duration::from_secs(20));
        set_priority(&mut st, urgent, 9, Duration::from_secs(1));
        st.jobs.remove(&j1);
        settle_owner(&mut st, &tenure, true);
        let (parked, rx) = nix_owner_polls(&mut st, &tenure, "tree-a");
        assert!(!parked);
        assert!(matches!(rx.try_recv(), Ok(PollReply::Exit)));
        assert!(
            st.jobs[&urgent].kicked,
            "the urgent job is the one evicted for"
        );
        assert!(!st.jobs[&old].kicked);
    }

    #[test]
    fn priority_bands_classify_positive_zero_and_negative() {
        for (priority, band) in [(100, "high"), (1, "high"), (0, "normal"), (-1, "low")] {
            assert_eq!(PRIORITY_BANDS[priority_band(priority)], band);
        }
    }

    // ---- evict after idle ----

    /// Pretend `tenure`'s owner became idle `ago`.
    fn idle_for(st: &mut State, tenure: &str, ago: Duration) {
        st.owners.get_mut(tenure).unwrap().idle_since = Some(Instant::now() - ago);
    }

    /// A state that keeps an idle owner for a minute.
    fn keeping_state() -> State {
        State {
            evict_after_idle: Duration::from_secs(60),
            ..State::default()
        }
    }

    /// A nix-runner owner for `instance`, made the way runnerd claims a first
    /// message, and now parked idle. Its tenure and its poll's receiver.
    fn parked_nix_owner(st: &mut State, instance: &str) -> (String, mpsc::Receiver<PollReply>) {
        let (reply, runner) = mpsc::channel();
        let id = st.next_id;
        st.next_id += 1;
        st.parked.push(ParkedPoll {
            machine: None,
            id,
            required: args(&[("required-nix", "true")]),
            lineage: Vec::new(),
            matchable_until: Instant::now() + Duration::from_secs(60),
            reply,
            tenure: None,
        });
        let (j, _r) = submit(st, nix_job(instance), instance);
        let tenure = answered_job(&runner)["tenure"]
            .as_str()
            .unwrap()
            .to_string();
        st.jobs.remove(&j);
        settle_owner(st, &tenure, true);
        let (parked, rx) = nix_owner_polls(st, &tenure, instance);
        assert!(parked);
        (tenure, rx)
    }

    #[test]
    fn a_panicking_eviction_step_does_not_end_lease_expiry() {
        let mut st = keeping_state();
        let first = park_generic(&mut st);
        let (j1, _r1) = submit(&mut st, keyed("a"), "one");
        let tenure = answered_job(&first)["tenure"].as_str().unwrap().to_string();
        st.jobs.remove(&j1);
        settle_owner(&mut st, &tenure, true);
        sweeper_tick(&mut st, |_| panic!("injected eviction panic"));
        assert_eq!(st.owners.len(), 1);
        st.owners.get_mut(&tenure).unwrap().lease_until = Instant::now() - Duration::from_secs(1);
        sweeper_tick(&mut st, |_| panic!("injected eviction panic"));
        assert!(st.owners.is_empty() && st.by_key.is_empty());
    }

    /// Every line the sweeper can print: the two sweeps, the eviction a
    /// requeued job causes, and the two eviction steps.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_sweeper_survives_an_unwritable_stderr() {
        let test = "the_sweeper_survives_an_unwritable_stderr";
        crate::unwritable_stderr::run(module_path!(), test, || {
            let mut st = keeping_state();
            let past = Instant::now() - Duration::from_secs(1);
            let claimed = |st: &mut State, entries: ArgTree, tag: &str| {
                let runner = park_generic(st);
                let (id, _) = submit(st, entries, tag);
                answered_job(&runner);
                id
            };
            let idle_owner = |st: &mut State| {
                let id = claimed(st, keyed("a"), "idle");
                let tenure = st.jobs.remove(&id).unwrap().tenure.unwrap();
                settle_owner(st, &tenure, true);
                let (parked, rx) = owner_polls(st, &tenure);
                assert!(parked);
                (tenure, rx)
            };

            let lapsed = claimed(&mut st, keyed("lapsed"), "lapsed");
            let tenure = st.jobs[&lapsed].tenure.clone().unwrap();
            st.owners.get_mut(&tenure).unwrap().lease_until = past;
            let given_up = claimed(&mut st, keyed("given-up"), "given-up");
            let tenure = st.jobs[&given_up].tenure.clone().unwrap();
            give_up(&mut st, &tenure, past - lease_ttl());
            for (tag, heard) in [("unaccepted", false), ("silent", true)] {
                let id = claimed(&mut st, args(&[("base", tag)]), tag);
                let nonce = st.jobs[&id].nonce.clone();
                let watch = Watch { until: past, heard };
                st.watched.insert(nonce, watch);
            }
            // Silent before its owner's first renewal, the lease still current.
            let starting = claimed(&mut st, keyed("starting"), "starting");
            let nonce = st.jobs[&starting].nonce.clone();
            let watch = Watch {
                until: past,
                heard: true,
            };
            st.watched.insert(nonce, watch);
            // Idle for long enough to be evicted for the job offered again.
            let (tenure, rx) = idle_owner(&mut st);
            idle_for(&mut st, &tenure, Duration::from_secs(61));
            sweeper_tick(&mut st, |_| {});
            assert!(matches!(rx.try_recv(), Ok(PollReply::Exit)));
            assert!(!st.jobs.contains_key(&starting));
            assert!(st.owners.is_empty() && st.jobs.len() == 1);

            let (tenure, rx) = idle_owner(&mut st);
            submit(&mut st, args(&[("base", "waiting")]), "waiting");
            idle_for(&mut st, &tenure, Duration::from_secs(61));
            sweeper_tick(&mut st, evict_idle_owners);
            assert!(matches!(rx.try_recv(), Ok(PollReply::Exit)));

            let (tenure, rx) = idle_owner(&mut st);
            st.owner_idle_max = Some(Duration::from_secs(60));
            idle_for(&mut st, &tenure, Duration::from_secs(61));
            sweeper_tick(&mut st, |st| evict_long_idle_owners(st, Instant::now()));
            assert!(matches!(rx.try_recv(), Ok(PollReply::Exit)));
        });
    }

    /// A parked owner idle for less than `evict_after_idle` is not kicked by a
    /// job that arrives; the sweep evicts it for that job once it has been.
    #[test]
    fn a_freshly_idle_owner_is_kept_until_the_sweep() {
        let mut st = keeping_state();
        let first = park_generic(&mut st);
        let (j1, _r1) = submit(&mut st, keyed("a"), "one");
        let tenure = answered_job(&first)["tenure"].as_str().unwrap().to_string();
        st.jobs.remove(&j1);
        settle_owner(&mut st, &tenure, true);
        let (parked, rx) = owner_polls(&mut st, &tenure);
        assert!(parked);
        let (other, _r) = submit(&mut st, args(&[("base", "other")]), "other");
        assert!(rx.try_recv().is_err(), "kicked inside the keep");
        evict_idle_owners(&mut st);
        assert!(rx.try_recv().is_err(), "swept inside the keep");
        assert_eq!(st.owners.len(), 1);
        idle_for(&mut st, &tenure, Duration::from_secs(61));
        evict_idle_owners(&mut st);
        assert!(matches!(rx.try_recv(), Ok(PollReply::Exit)));
        assert!(st.owners.is_empty() && st.by_key.is_empty());
        assert!(st.jobs[&other].kicked);
    }

    /// With a longest idle time an owner leaves though nothing waits, later if its
    /// image asks for longer; without one, never.
    #[test]
    fn a_long_idle_owner_leaves_though_nothing_waits() {
        for (max, own, kept, gone) in [
            (Some(600), None, 599, Some(601)),
            (Some(600), Some(900), 899, Some(901)),
            (Some(600), Some(30), 599, Some(601)),
            (None, None, 1_000_000, None),
        ] {
            let mut st = keeping_state();
            st.owner_idle_max = max.map(Duration::from_secs);
            let first = park_generic(&mut st);
            let (j1, _r1) = submit(&mut st, keyed("a"), "one");
            let tenure = answered_job(&first)["tenure"].as_str().unwrap().to_string();
            st.jobs.remove(&j1);
            settle_owner_idle(&mut st, &tenure, true, own.map(Duration::from_secs));
            let (parked, rx) = owner_polls(&mut st, &tenure);
            assert!(parked);
            idle_for(&mut st, &tenure, Duration::from_secs(kept));
            evict_long_idle_owners(&mut st, Instant::now());
            assert!(rx.try_recv().is_err(), "left after {kept} s");
            if let Some(gone) = gone {
                idle_for(&mut st, &tenure, Duration::from_secs(gone));
                evict_long_idle_owners(&mut st, Instant::now());
                assert!(matches!(rx.try_recv(), Ok(PollReply::Exit)));
                assert!(st.owners.is_empty() && st.by_key.is_empty() && st.parked.is_empty());
            }
        }
    }

    /// An image's own idle period replaces the server's for its owner: here
    /// the server keeps nobody, and the owner is kept for its two minutes.
    #[test]
    fn an_image_idle_period_replaces_the_servers() {
        let mut st = State::default();
        let first = park_generic(&mut st);
        let (j1, _r1) = submit(&mut st, keyed("a"), "one");
        let tenure = answered_job(&first)["tenure"].as_str().unwrap().to_string();
        st.jobs.remove(&j1);
        settle_owner_idle(&mut st, &tenure, true, Some(Duration::from_secs(120)));
        let (parked, rx) = owner_polls(&mut st, &tenure);
        assert!(parked);
        let (other, _r) = submit(&mut st, args(&[("base", "other")]), "other");
        assert!(rx.try_recv().is_err(), "kicked inside the image's keep");
        idle_for(&mut st, &tenure, Duration::from_secs(61));
        evict_idle_owners(&mut st);
        assert!(rx.try_recv().is_err(), "swept inside the image's keep");
        idle_for(&mut st, &tenure, Duration::from_secs(121));
        evict_idle_owners(&mut st);
        assert!(matches!(rx.try_recv(), Ok(PollReply::Exit)));
        assert!(st.jobs[&other].kicked);
    }

    /// An owner that parks inside the keep with a job waiting parks; it does
    /// not leave until it has been idle long enough. A message for it in the
    /// meantime is its own, and resets the clock.
    #[test]
    fn an_owner_parking_inside_the_keep_parks() {
        let mut st = keeping_state();
        let (reply, runner) = mpsc::channel();
        let id = st.next_id;
        st.next_id += 1;
        st.parked.push(ParkedPoll {
            machine: None,
            id,
            required: args(&[("required-nix", "true")]),
            lineage: Vec::new(),
            matchable_until: Instant::now() + Duration::from_secs(60),
            reply,
            tenure: None,
        });
        let (j1, _r1) = submit(&mut st, nix_job("tree-a"), "a");
        let tenure = answered_job(&runner)["tenure"]
            .as_str()
            .unwrap()
            .to_string();
        let (_jb, _rb) = submit(&mut st, nix_job("tree-b"), "b");
        st.jobs.remove(&j1);
        settle_owner(&mut st, &tenure, true);
        let (parked, rx) = nix_owner_polls(&mut st, &tenure, "tree-a");
        assert!(parked);
        // Its own instance's message is handed over, and it is busy again.
        idle_for(&mut st, &tenure, Duration::from_secs(61));
        let (j2, _r2) = submit(&mut st, nix_job("tree-a"), "a2");
        assert!(matches!(rx.try_recv(), Ok(PollReply::Job(_))));
        assert!(st.owners[&tenure].idle_since.is_none());
        evict_idle_owners(&mut st);
        assert_eq!(st.owners.len(), 1);
        st.jobs.remove(&j2);
        settle_owner(&mut st, &tenure, true);
        let (parked, rx) = nix_owner_polls(&mut st, &tenure, "tree-a");
        assert!(parked, "idle again from now, so inside the keep");
        idle_for(&mut st, &tenure, Duration::from_secs(61));
        evict_idle_owners(&mut st);
        assert!(matches!(rx.try_recv(), Ok(PollReply::Exit)));
        assert!(st.owners.is_empty());
    }

    /// The sweep, like the other two eviction points, evicts one owner per
    /// waiting job.
    #[test]
    fn the_sweep_evicts_one_owner_per_waiting_job() {
        let mut st = keeping_state();
        let mut polls = Vec::new();
        for instance in ["a", "b"] {
            let (tenure, rx) = parked_nix_owner(&mut st, instance);
            idle_for(&mut st, &tenure, Duration::from_secs(61));
            polls.push(rx);
        }
        let (_jc, _rc) = submit(&mut st, nix_job("tree-c"), "c");
        // Arrival kicks one at once: both are past the keep.
        let exits = |polls: &[mpsc::Receiver<PollReply>]| {
            polls
                .iter()
                .filter(|rx| matches!(rx.try_recv(), Ok(PollReply::Exit)))
                .count()
        };
        assert_eq!(exits(&polls), 1);
        evict_idle_owners(&mut st);
        assert_eq!(exits(&polls), 0, "a second owner left for the same job");
        assert_eq!(st.owners.len(), 1);
    }

    /// The owner idle longest leaves, whichever polled last, both when a job
    /// arrives and in the sweep.
    #[test]
    fn the_owner_idle_longest_is_evicted() {
        for sweep in [false, true] {
            for oldest in 0..3 {
                let mut st = keeping_state();
                let owners = ["a", "b", "c"].map(|name| parked_nix_owner(&mut st, name));
                let pass = |st: &mut State| {
                    for (i, (tenure, _)) in owners.iter().enumerate() {
                        let idle = if i == oldest { 900 } else { 61 + i as u64 };
                        idle_for(st, tenure, Duration::from_secs(idle));
                    }
                };
                if !sweep {
                    pass(&mut st);
                }
                let (_id, _reply) = submit(&mut st, nix_job("tree-d"), "d");
                if sweep {
                    pass(&mut st);
                    evict_idle_owners(&mut st);
                }
                for (i, (_, rx)) in owners.iter().enumerate() {
                    let left = matches!(rx.try_recv(), Ok(PollReply::Exit));
                    assert_eq!(left, i == oldest, "sweep {sweep}, {oldest} is idle longest");
                }
            }
        }
    }

    /// A warm runner that belongs to nobody leaves before any owner.
    #[test]
    fn a_warm_runner_leaves_before_an_owner() {
        let mut st = keeping_state();
        let (reply, warm) = mpsc::channel();
        let id = st.next_id;
        st.next_id += 1;
        st.parked.push(ParkedPoll {
            id,
            required: args(&[("base", "warm")]),
            lineage: vec![args(&[("required-nix", "true")])],
            matchable_until: Instant::now() + Duration::from_secs(60),
            reply,
            tenure: None,
            machine: None,
        });
        let (tenure, owner) = parked_nix_owner(&mut st, "a");
        idle_for(&mut st, &tenure, Duration::from_secs(900));
        let (_id, _reply) = submit(&mut st, nix_job("tree-b"), "b");
        assert!(matches!(warm.try_recv(), Ok(PollReply::Exit)));
        assert!(owner.try_recv().is_err());
    }

    /// The sweep picks the job it evicts for in dispatch order, as the other
    /// eviction points do: the urgent one, though it arrived later.
    #[test]
    fn the_sweep_evicts_for_the_urgent_waiting_job() {
        let mut st = keeping_state();
        let (tenure, rx) = parked_nix_owner(&mut st, "tree-a");
        let (old, ro) = submit(&mut st, nix_job("tree-old"), "old");
        let (urgent, ru) = submit(&mut st, nix_job("tree-urgent"), "urgent");
        std::mem::forget((ro, ru));
        set_priority(&mut st, old, 0, Duration::from_secs(20));
        set_priority(&mut st, urgent, 9, Duration::from_secs(1));
        assert!(rx.try_recv().is_err(), "kicked inside the keep");
        idle_for(&mut st, &tenure, Duration::from_secs(61));
        evict_idle_owners(&mut st);
        assert!(matches!(rx.try_recv(), Ok(PollReply::Exit)));
        assert!(st.jobs[&urgent].kicked);
        assert!(!st.jobs[&old].kicked);
    }

    #[test]
    fn pools_break_the_queue_out_by_priority_band() {
        let mut st = State::default();
        pend(&mut st, "hi", 5, Duration::from_secs(1));
        pend(&mut st, "hi2", 1, Duration::from_secs(1));
        pend(&mut st, "mid", 0, Duration::from_secs(1));
        pend(&mut st, "lo", -1, Duration::from_secs(1));
        let snap = pools_from_state(&st, Instant::now());
        let pool = &snap["pools"].as_array().unwrap()[0];
        assert_eq!(pool["queued_jobs"], 4);
        assert_eq!(
            pool["queued_by_priority"],
            serde_json::json!({"high": 2, "normal": 1, "low": 1})
        );
    }

    /// An owner on a generic slot is not evicted for host work, by the sweep or
    /// as it parks: a generic runner could not take the job anyway.
    #[test]
    fn a_waiting_host_job_never_evicts_a_generic_owner() {
        let now = Instant::now();
        let mut st = State::default();
        let host = mac_job("darwin-arm64/xcode", &native_image(), pending(now), now);
        st.jobs.insert(9001, host);
        assert_eq!(first_waiting(&st, &[ArgTree::new()], now), None);
        // Ordinary work on the same slot still is a reason to evict.
        let linux = pend(&mut st, "linux", 0, Duration::from_secs(1));
        assert_eq!(first_waiting(&st, &[ArgTree::new()], now), Some(linux));
    }

    // ---- limits per key (design/runner-protocol.md) ----

    /// A job of `client`, offered to whoever is parked.
    fn submit_for(st: &mut State, client: &str, tag: &str) -> (u64, mpsc::Receiver<DispatchEvent>) {
        // Inserted without an offer first: `submit` offers before a client
        // could be set.
        let parked = std::mem::take(&mut st.parked);
        let (id, rx) = submit(st, args(&[("base", "image"), ("tag", tag)]), tag);
        st.parked = parked;
        st.jobs.get_mut(&id).expect("job present").clients = vec![client.to_string()];
        offer_job(st, id);
        (id, rx)
    }

    fn inflight(st: &State, id: u64) -> bool {
        matches!(st.jobs[&id].phase, Phase::Inflight)
    }

    #[test]
    fn a_limit_is_a_whole_number_and_zero_or_nothing_is_none() {
        assert_eq!(parse_limit(""), Some(None));
        assert_eq!(parse_limit("0"), Some(None));
        assert_eq!(parse_limit(" 12 "), Some(Some(12)));
        assert_eq!(parse_limit("-1"), None);
        assert_eq!(parse_limit("ten"), None);
    }

    #[test]
    fn a_client_at_its_running_limit_leaves_the_runner_to_others() {
        let mut st = State {
            max_running: Some(1),
            ..State::default()
        };
        let _polls = [park_generic(&mut st), park_generic(&mut st)];
        let (first, _a) = submit_for(&mut st, "busy", "one");
        let (second, _b) = submit_for(&mut st, "busy", "two");
        assert!(inflight(&st, first));
        assert!(!inflight(&st, second), "held although a runner is parked");
        let late = pending_deadline_error(&st, &st.jobs[&second]);
        assert_eq!(
            late.status(),
            429,
            "the caller is busy, no runner is missing"
        );
        assert_eq!(best_pending(&st, &ArgTree::new()), None);

        let (other, _c) = submit_for(&mut st, "quiet", "three");
        assert!(inflight(&st, other));
    }

    #[test]
    fn a_held_job_gets_the_place_of_one_that_ends() {
        let mut st = State {
            max_running: Some(1),
            ..State::default()
        };
        let _polls = [park_generic(&mut st), park_generic(&mut st)];
        let (first, _a) = submit_for(&mut st, "busy", "one");
        let (second, _b) = submit_for(&mut st, "busy", "two");
        let (third, _c) = submit_for(&mut st, "busy", "three");

        let done = remove_job(&mut st, first);
        offer_held(&mut st, &done.clients);
        assert!(inflight(&st, second), "the oldest held job runs next");
        assert!(!inflight(&st, third));
    }

    #[test]
    fn without_limits_nothing_is_held_or_refused() {
        let mut st = State::default();
        let _polls = [park_generic(&mut st), park_generic(&mut st)];
        let (first, _a) = submit_for(&mut st, "busy", "one");
        let (second, _b) = submit_for(&mut st, "busy", "two");
        assert!(inflight(&st, first) && inflight(&st, second));
        let (_third, _c) = submit_for(&mut st, "busy", "three");
        assert!(admit_to(&st, &["busy".to_string()]).is_ok());
    }

    #[test]
    fn a_client_with_too_much_waiting_is_told_to_come_back() {
        let mut st = State {
            max_waiting: Some(2),
            ..State::default()
        };
        let (_first, _a) = submit_for(&mut st, "crowded", "one");
        assert!(admit_to(&st, &["crowded".to_string()]).is_ok());
        let (second, _b) = submit_for(&mut st, "crowded", "two");
        let refused = admit_to(&st, &["crowded".to_string()]).expect_err("two are waiting");
        assert_eq!(refused.status(), 429);
        assert!(refused.message().contains("Try again later"));
        // Others are not affected, and neither is a request that named no key.
        assert!(admit_to(&st, &["quiet".to_string()]).is_ok());
        assert!(admit_to(&st, &[]).is_ok());
        // A job that runs no longer waits.
        let _poll = park_generic(&mut st);
        offer_job(&mut st, second);
        assert!(admit_to(&st, &["crowded".to_string()]).is_ok());
    }

    #[test]
    fn no_owner_is_evicted_for_a_held_job() {
        let mut st = State {
            max_running: Some(1),
            ..State::default()
        };
        let _poll = park_generic(&mut st);
        let (_first, _a) = submit_for(&mut st, "busy", "one");
        let (_second, _b) = submit_for(&mut st, "busy", "two");
        let now = Instant::now();
        assert_eq!(first_waiting(&st, &[ArgTree::new()], now), None);
        let (other, _c) = submit_for(&mut st, "quiet", "three");
        assert_eq!(first_waiting(&st, &[ArgTree::new()], now), Some(other));
    }

    /// `/start` answers before the request has a job, so the request itself
    /// counts until then.
    #[test]
    fn an_admitted_request_counts_until_it_has_a_job() {
        let st = State {
            max_waiting: Some(2),
            ..State::default()
        };
        let keys = ["preparing".to_string()];
        let first = admit_to(&st, &keys).expect("nothing waits");
        let second = admit_to(&st, &keys).expect("one waits");
        assert_eq!(admit_to(&st, &keys).expect_err("two wait").status(), 429);
        // Its first job was dispatched; ending later frees nothing twice.
        first.as_ref().expect("a limit is set").release();
        let third = admit_to(&st, &keys).expect("one waits");
        drop(first);
        assert!(admit_to(&st, &keys).is_err());
        // Ended without a job.
        drop((second, third));
        assert!(!preparing().contains_key("preparing"));
    }

    /// Another key beside the one its work needs buys a caller nothing.
    #[test]
    fn a_job_counts_against_each_of_its_keys() {
        let mut st = State {
            max_running: Some(1),
            ..State::default()
        };
        let _polls = [park_generic(&mut st), park_generic(&mut st)];
        let (first, _a) = submit_for(&mut st, "real", "one");
        let (second, _b) = submit(&mut st, args(&[("base", "image"), ("tag", "two")]), "two");
        assert!(inflight(&st, second), "no key, no limit");
        let _poll = park_generic(&mut st);
        let parked = std::mem::take(&mut st.parked);
        let (third, _c) = submit(&mut st, args(&[("base", "image"), ("tag", "x")]), "x");
        st.parked = parked;
        st.jobs.get_mut(&third).expect("job present").clients =
            vec!["added".to_string(), "real".to_string()];
        offer_job(&mut st, third);
        assert!(!inflight(&st, third));
        let done = remove_job(&mut st, first);
        offer_held(&mut st, &done.clients);
        assert!(inflight(&st, third));
    }

    /// A job evicts one runner, also when it is handed back or when another
    /// job of its key ends while it waits.
    #[test]
    fn a_waiting_job_evicts_one_runner_under_a_limit() {
        let mut st = State {
            max_running: Some(3),
            ..State::default()
        };
        let _polls = [park_generic(&mut st), park_generic(&mut st)];
        let (first, _a) = submit_for(&mut st, "busy", "one");
        let (second, _b) = submit_for(&mut st, "busy", "two");
        assert!(inflight(&st, first) && inflight(&st, second));
        // Warm runners that cannot take the job, but could make room for it.
        let warm: Vec<_> = (0..3)
            .map(|_| {
                let rx = park_generic(&mut st);
                let poll = st.parked.last_mut().expect("just parked");
                poll.required = args(&[("base", "another")]);
                poll.lineage = vec![ArgTree::new()];
                rx
            })
            .collect();
        let exits = || {
            warm.iter()
                .filter(|rx| matches!(rx.try_recv(), Ok(PollReply::Exit)))
                .count()
        };
        requeue(&mut st, first, None);
        assert_eq!(exits(), 1, "handed back: one runner leaves for it");
        let done = remove_job(&mut st, second);
        offer_held(&mut st, &done.clients);
        assert_eq!(exits(), 0, "it already made one leave");
    }

    /// An owner that dies gives its job's place back.
    #[test]
    fn a_lapsed_owners_place_goes_to_a_held_job() {
        let mut st = State {
            max_running: Some(1),
            ..State::default()
        };
        let _first = park_generic(&mut st);
        let parked = std::mem::take(&mut st.parked);
        let (keyed_job, _a) = submit(&mut st, keyed("a"), "keyed");
        st.jobs.get_mut(&keyed_job).expect("job present").clients = vec!["busy".to_string()];
        st.parked = parked;
        offer_job(&mut st, keyed_job);
        assert!(inflight(&st, keyed_job));
        let tenure = st.by_key.values().next().expect("an owner").clone();
        let _second = park_generic(&mut st);
        let (held_job, _b) = submit_for(&mut st, "busy", "held");
        assert!(!inflight(&st, held_job));
        lapse_owner(&mut st, &tenure);
        assert!(inflight(&st, held_job));
    }
}
