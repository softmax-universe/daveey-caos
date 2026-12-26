//! Secrets during a run (SPEC.md, "Secrets"; design/secrets.md): what a
//! request's SecretReaderKeys hold, which images evaluation granted them to,
//! and injection at dispatch.
//!
//! A grant is decided where evaluation applies a directory's `.caos-expr`. A
//! pushed secret carries the trees it is granted to, so the decision is a
//! lookup: is this directory, or the image it evaluated to, one of them. A
//! granted image is marked with `secret-hash` and recorded; dispatch injects
//! only into a job whose ArgTree is a superset of a recorded image. The record
//! is what proves the image came from this server's evaluation: `secret-hash`
//! alone is visible to anyone who has seen a granted run.
//!
//! Records are kept in redis as well as here, so a restart does not forget
//! them and a cached walk needs nothing replayed. A record is a fact about a
//! scope that names every input to the grant, so no build's answer differs
//! and they are not namespaced.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use caos_eval::EvalHost;
use caos_world::secrets::Reader;

use crate::compute::{list_append_many, list_read, sorted_set_count, sorted_set_touch};
use crate::secret_store::Stored;
use crate::{Config, HttpError};

/// The secrets a run carries, fixed at admission and passed to every sub-run.
#[derive(Clone, Default)]
pub(crate) struct Context {
    stored: Arc<Vec<Stored>>,
    /// The digest of every SecretReaderKey the request presented, held or not,
    /// so every dispatch of the run can be checked against the blacklist and
    /// counted for them (`mod usage`).
    reader_digests: Vec<String>,
    /// Every input a grant depends on: the stores' trees, which hold the
    /// approved trees themselves, and the session. A push or another session
    /// sees none of this run's records.
    scope: String,
    session: Option<String>,
    /// The session's head tree, when a `reader:@=` grant names it.
    head: Option<String>,
    /// The caller said it is a synthetic probe (`PROBE_HEADER`). Nothing to do
    /// with secrets: it is here because this context is what follows a request
    /// into every sub-run and evaluation, which is where the metrics need it.
    /// It decides no grant and is in no cache key.
    probe: bool,
    /// The request's scheduling priority (`PRIORITY_HEADER`), carried here for
    /// the same reason as `probe`: this context follows a request into every
    /// sub-run. It decides no grant and is in no cache key.
    priority: i32,
    /// The keys the request's jobs count against (design/runner-protocol.md,
    /// "Limits per key"); see [`clients_of`]. Empty when it named no key.
    clients: Vec<String>,
    /// The request's place among those that wait (`runner::admit`).
    admission: Option<Arc<crate::runner::Admission>>,
    /// The started call this is the work of (`mod cancel`).
    call: Option<Arc<crate::cancel::Call>>,
}

/// How far back a SecretReaderKey still counts as active.
const ACTIVE_WINDOW_SECS: u64 = 24 * 60 * 60;

/// The redis sorted set of reader-key digests, scored by when each was last
/// used. In redis so that a restart does not empty the count for a day.
fn active_key(config: &Config) -> String {
    if config.cache_namespace.is_empty() {
        "caos:secret-readers:active".to_string()
    } else {
        format!("caos:secret-readers:active:{}", config.cache_namespace)
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The secrets half of `GET /metrics`, in Prometheus text format. Nothing when
/// redis cannot be asked: no series, since zero would be a claim.
pub(crate) fn metrics(config: &Config) -> String {
    let since = unix_now().saturating_sub(ACTIVE_WINDOW_SECS);
    match sorted_set_count(&config.redis_addr, &active_key(config), since) {
        Ok(count) => format!(
            "# HELP caos_secret_reader_keys_active Distinct SecretReaderKeys that hold secrets and were named on a request in the last 24 hours.\n\
             # TYPE caos_secret_reader_keys_active gauge\n\
             caos_secret_reader_keys_active {count}\n"
        ),
        Err(error) => {
            eprintln!("secrets: cannot count the reader keys in use: {error}");
            String::new()
        }
    }
}

/// The keys a request counts against, as digests: those that hold secrets or,
/// when none does, all it named. A job counts against each of them, so adding a
/// key to the one its work needs does not get a caller a fresh limit.
fn clients_of(holding: &[String], named: &[String]) -> Vec<String> {
    let mut digests = if holding.is_empty() { named } else { holding }.to_vec();
    digests.sort();
    digests.dedup();
    digests
}

impl Context {
    /// Resolve a request's SecretReaderKeys (space-separated) and session.
    pub(crate) fn admit(
        config: &Config,
        readers: &str,
        session: Option<&str>,
    ) -> Result<Context, HttpError> {
        let keys: Vec<String> = readers.split_whitespace().map(str::to_string).collect();
        if keys.is_empty() {
            return Ok(Context::default());
        }
        let reader_digests = crate::blacklist::key_digests(&keys);
        crate::blacklist::check_reader_keys(config, &reader_digests)?;
        let (stored, trees) =
            crate::secret_store::load(config, &keys).map_err(|e| HttpError::new(400, e))?;
        // Remember which keys were used, for `metrics`. By digest: a key is a
        // credential, and the count needs only to tell two apart.
        let used: Vec<String> = trees
            .iter()
            .map(|held| crate::blacklist::key_digest(&held.key))
            .collect();
        let clients = clients_of(&used, &reader_digests);
        if !used.is_empty() {
            let now = unix_now();
            if let Err(error) = sorted_set_touch(
                &config.redis_addr,
                &active_key(config),
                now,
                &used,
                now.saturating_sub(ACTIVE_WINDOW_SECS),
            ) {
                eprintln!("secrets: cannot record the reader keys in use: {error}");
            }
        }
        let session = session.filter(|c| !c.is_empty()).map(str::to_string);
        let mut head = None;
        for reader in stored.iter().flat_map(|s| &s.readers) {
            let Reader::Session { session: id, .. } = reader else {
                continue;
            };
            if Some(id) == session.as_ref() && head.is_none() {
                head = session_head(config, id).unwrap_or_else(|e| {
                    eprintln!("secrets: session {id}: {e}");
                    None
                });
            }
        }
        let named = session.as_deref().unwrap_or("");
        let trees: Vec<&str> = trees.iter().map(|held| held.tree.as_str()).collect();
        let scope = format!("{}|{named}", trees.join(","));
        Ok(Context {
            scope,
            stored: Arc::new(stored),
            reader_digests,
            session,
            head,
            probe: false,
            priority: 0,
            clients,
            admission: None,
            call: None,
        })
    }

    /// The same context, at scheduling priority `priority` (clamped).
    pub(crate) fn with_priority(mut self, priority: i64) -> Context {
        self.priority = crate::runner::clamp_priority(priority);
        self
    }

    pub(crate) fn priority(&self) -> i32 {
        self.priority
    }

    /// The same context, for a caller that did or did not mark itself a probe.
    pub(crate) fn probing(mut self, probe: bool) -> Context {
        self.probe = probe;
        self
    }

    pub(crate) fn reader_digests(&self) -> &[String] {
        &self.reader_digests
    }

    pub(crate) fn probe(&self) -> bool {
        self.probe
    }

    pub(crate) fn clients(&self) -> &[String] {
        &self.clients
    }

    /// The same context, once `runner::admit` lets its request start work: 429
    /// while one of its keys has too much waiting.
    pub(crate) fn admitted(mut self) -> Result<Context, HttpError> {
        self.admission = crate::runner::admit(&self.clients)?;
        Ok(self)
    }

    pub(crate) fn admission(&self) -> Option<Arc<crate::runner::Admission>> {
        self.admission.clone()
    }

    /// The same context, for the work of `call`.
    pub(crate) fn of_call(mut self, call: Arc<crate::cancel::Call>) -> Context {
        self.call = Some(call);
        self
    }

    /// A context that counts against `clients` and holds nothing.
    #[cfg(test)]
    pub(crate) fn of_clients(clients: &[&str]) -> Context {
        Context {
            clients: clients.iter().map(|key| key.to_string()).collect(),
            ..Context::default()
        }
    }

    pub(crate) fn call(&self) -> Option<&Arc<crate::cancel::Call>> {
        self.call.as_ref()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.stored.is_empty()
    }

    /// What a walk's result depends on besides its tree and path: `None` with
    /// no secrets, since then it depends on nothing more.
    pub(crate) fn walk_key(&self) -> Option<String> {
        (!self.is_empty()).then(|| format!("{}|{}", self.scope, self.head.as_deref().unwrap_or("")))
    }

    /// Whether `secret` is granted to the directory `node`, which evaluated to
    /// `value` (both tree oids).
    ///
    /// A pushed tree may name either. `secrets-push` sends the directory. The
    /// image a tool builds always depends on the build of caos that built it,
    /// and on what its own dependencies were granted; the directory depends on
    /// the build only where a parent expression builds something into it,
    /// which caos's do not (design/secrets.md has the comparison). An image
    /// written by hand is honored all the same.
    fn grants(&self, config: &Config, secret: &Stored, node: &str, value: &str) -> bool {
        let mut trees = secret.trees.iter();
        if trees.any(|tree| tree == node || tree == value) {
            return true;
        }
        let Some(head) = self.head.as_deref() else {
            return false;
        };
        secret.readers.iter().any(|reader| match reader {
            Reader::Session { path, session } => {
                self.session.as_deref() == Some(session.as_str())
                    && crate::approved::session_approves(config, head, path, node)
            }
            Reader::Locator { .. } => false,
        })
    }
}

// ---- records ----------------------------------------------------------------

/// Bounds the in-memory map; forgetting only means a later redis read.
const MEMORY_CAP: usize = 1_000_000;

/// A granted image's entries and the names granted, by scope. In front of a
/// redis list per scope; a scope present here holds everything redis does, so
/// only a successful read may put one here.
type Record = (BTreeMap<String, String>, Vec<String>);
static RECORDS: Mutex<Option<HashMap<String, Vec<Record>>>> = Mutex::new(None);

fn records_key(scope: &str) -> String {
    format!("caos:secrets:records:{}", blob_oid(scope.as_bytes()))
}

/// The records of `scope`, loading them from redis the first time. A failed
/// read is an error (503, so the caller may retry), never an empty list.
///
/// An entry that does not parse is logged and skipped, so it grants nothing.
/// Failing instead would stop every dispatch of the scope for as long as the
/// entry is stored, and [`record_grant`], which reads first, could never
/// record that grant again.
fn records(config: &Config, scope: &str) -> Result<Vec<Record>, HttpError> {
    if let Some(hit) = RECORDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|r| r.get(scope).cloned())
    {
        return Ok(hit);
    }
    let key = records_key(scope);
    let loaded: Vec<Record> = list_read(&config.redis_addr, &key)
        .map_err(|e| {
            let message = format!("secrets: reading the records of a scope: {e}");
            eprintln!("{message}");
            HttpError::new(503, message)
        })?
        .iter()
        .enumerate()
        .filter_map(|(index, text)| match serde_json::from_str(text) {
            Ok(record) => Some(record),
            // Not the error's own message, which can quote the record.
            Err(e) => {
                log_line!(
                    "secrets: skipping entry {index} of {key}, which does not parse: \
                     {:?} error at line {} column {}",
                    e.classify(),
                    e.line(),
                    e.column()
                );
                None
            }
        })
        .collect();
    let mut guard = RECORDS.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() >= MEMORY_CAP {
        map.clear();
    }
    Ok(map.entry(scope.to_string()).or_insert(loaded).clone())
}

fn record_grant(config: &Config, scope: &str, record: Record) -> Result<(), HttpError> {
    if records(config, scope)?.iter().any(|(e, _)| *e == record.0) {
        return Ok(());
    }
    let text = serde_json::to_string(&record).expect("a record serializes");
    // Only onto a scope still held: one made here, after another thread cleared
    // the map, would hold this record alone.
    if let Some(held) = RECORDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|r| r.get_mut(scope))
    {
        held.push(record);
    }
    if let Err(e) = list_append_many(&config.redis_addr, &[(records_key(scope), text)]) {
        eprintln!("secrets: recording a grant: {e}");
    }
    Ok(())
}

// ---- granting ---------------------------------------------------------------

/// [`EvalHost::evaluated`] for the server: mark and record `value` when it, or
/// the directory `node` it was evaluated from, is a tree one of the run's
/// secrets is granted to.
pub(crate) fn evaluated(
    config: &Config,
    host: &dyn EvalHost,
    context: &Context,
    node: &str,
    value: (String, String),
) -> Result<(String, String), String> {
    if context.is_empty() {
        return Ok(value);
    }
    let granted: Vec<&Stored> = context
        .stored
        .iter()
        .filter(|secret| context.grants(config, secret, node, &value.1))
        .collect();
    if granted.is_empty() {
        return Ok(value);
    }
    let mut names: Vec<String> = granted.iter().map(|s| s.name.clone()).collect();
    if value.0 != "tree" {
        eprintln!(
            "secrets: {names:?} match a node that evaluates to a {}, which cannot carry a grant",
            value.0
        );
        return Ok(value);
    }
    // A value built on a granted image already carries that image's mark —
    // one `secret-hash` per ArgTree, so it is replaced by the union.
    let mut image = value.1.clone();
    let existing =
        crate::compute::image_entries(config, &image).map_err(|e| e.message().to_string())?;
    if existing.contains_key(caos_world::SECRET_HASH_ARG) {
        names.extend(
            records(config, &context.scope)
                .map_err(|e| e.message().to_string())?
                .into_iter()
                .filter(|(recorded, _)| *recorded == existing)
                .flat_map(|(_, names)| names),
        );
        names.sort();
        names.dedup();
        image = crate::compute::unbind(config, &image, caos_world::SECRET_HASH_ARG)
            .map_err(|e| e.message().to_string())?;
    }
    let pairs: Vec<(&str, &str)> = context
        .stored
        .iter()
        .filter(|s| names.contains(&s.name))
        .map(|s| (s.name.as_str(), s.entropy.as_str()))
        .collect();
    let digest = blob_oid(&caos_world::secret_hash_material(&pairs));
    let entry = gix::objs::tree::Entry {
        mode: gix::objs::tree::EntryKind::Blob.into(),
        filename: caos_world::SECRET_HASH_ARG.into(),
        oid: host.post_object("blob", digest.as_bytes())?,
    };
    let marked = caos_eval::curry(host, &image, vec![entry])?.to_string();
    let entries =
        crate::compute::image_entries(config, &marked).map_err(|e| e.message().to_string())?;
    record_grant(config, &context.scope, (entries, names.clone()))
        .map_err(|e| e.message().to_string())?;
    eprintln!("secrets: granted {names:?} to {marked}");
    Ok(("tree".to_string(), marked))
}

/// The secrets a job may read: those of every image evaluation granted in this
/// run's scope whose entries the job's ArgTree contains. Returns (name, value).
pub(crate) fn grant(
    config: &Config,
    context: &Context,
    arg_entries: &BTreeMap<String, String>,
) -> Result<Vec<(String, String)>, HttpError> {
    let names = granted_names(config, context, arg_entries)?;
    let out: Vec<(String, String)> = context
        .stored
        .iter()
        .filter(|s| names.contains(&s.name))
        .map(|s| (s.name.clone(), s.value.clone()))
        .collect();
    for (name, _) in &out {
        eprintln!("secret {name}: granted to this job");
    }
    Ok(out)
}

/// The names [`grant`] would inject, sorted.
pub(crate) fn granted_names(
    config: &Config,
    context: &Context,
    arg_entries: &BTreeMap<String, String>,
) -> Result<Vec<String>, HttpError> {
    if context.is_empty() {
        return Ok(Vec::new());
    }
    let mut names = HashSet::new();
    for (entries, granted) in records(config, &context.scope)? {
        if entries.iter().all(|(k, v)| arg_entries.get(k) == Some(v)) {
            names.extend(granted);
        }
    }
    let mut names: Vec<String> = names.into_iter().collect();
    names.sort();
    Ok(names)
}

/// The tree of the session's head commit, or `None` with no head yet.
fn session_head(config: &Config, session: &str) -> Result<Option<String>, String> {
    let repo = config.repo.to_thread_local();
    // Under its v4 name, or for a session recorded before the rename, v3.
    let names = session_protocol::v3::refs::head_refs(session)?;
    let Some((refname, mut reference)) = names.iter().find_map(|refname| {
        repo.find_reference(refname.as_str())
            .ok()
            .map(|reference| (refname, reference))
    }) else {
        return Ok(None);
    };
    // If the commit's own file can't be read, this loads the index of the pack that has it.
    if let Some(id) = reference.try_id() {
        let _ = crate::storage::find_object(&repo, id.detach());
    }
    let tree = reference
        .peel_to_commit()
        .map_err(|e| format!("{refname}: {e}"))?
        .tree_id()
        .map_err(|e| format!("{refname}: {e}"))?
        .to_string();
    Ok(Some(tree))
}

fn blob_oid(bytes: &[u8]) -> String {
    gix::objs::compute_hash(gix::hash::Kind::Sha1, gix::objs::Kind::Blob, bytes)
        .expect("hashing bytes")
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::{clients_of, granted_names, record_grant, records_key, Context, Record};
    use crate::compute::list_append_many;
    use crate::compute::native_identity_tests::{Fault, Faults, Fixture};
    use crate::secret_store::Stored;

    fn record(name: &str) -> Record {
        let entries = BTreeMap::from([("base".to_string(), name.to_string())]);
        (entries, vec![name.to_string()])
    }

    /// A redis holding one record, "stored", of the returned context's scope.
    fn stored_grant(faults: Faults) -> (Fixture, Context) {
        let fixture = Fixture::with_faults(faults);
        // The records in memory are process-wide, so each test needs its own.
        let scope = fixture.config.cache_namespace.clone();
        let text = serde_json::to_string(&record("stored")).unwrap();
        list_append_many(&fixture.config.redis_addr, &[(records_key(&scope), text)]).unwrap();
        let secret = Stored {
            name: "stored".into(),
            entropy: String::new(),
            value: String::new(),
            readers: Vec::new(),
            trees: Vec::new(),
        };
        let context = Context {
            stored: Arc::new(vec![secret]),
            scope,
            ..Context::default()
        };
        (fixture, context)
    }

    /// The names a job carrying the entries of both records would get.
    fn names(fixture: &Fixture, context: &Context, job: &str) -> Result<Vec<String>, u16> {
        granted_names(&fixture.config, context, &record(job).0).map_err(|e| e.status())
    }

    #[test]
    fn a_failed_read_of_the_records_is_an_error_and_is_not_remembered() {
        static READS: AtomicUsize = AtomicUsize::new(0);
        let (fixture, context) = stored_grant(|args| {
            (args[0] == "LRANGE" && READS.fetch_add(1, Ordering::SeqCst) == 0)
                .then_some(Fault::Fails)
        });
        assert_eq!(names(&fixture, &context, "stored"), Err(503));
        assert_eq!(
            names(&fixture, &context, "stored"),
            Ok(vec!["stored".to_string()])
        );
    }

    #[test]
    fn a_grant_recorded_after_a_failed_read_does_not_hide_the_stored_ones() {
        static READS: AtomicUsize = AtomicUsize::new(0);
        let (fixture, context) = stored_grant(|args| {
            (args[0] == "LRANGE" && READS.fetch_add(1, Ordering::SeqCst) < 2)
                .then_some(Fault::Fails)
        });
        let grant = || record_grant(&fixture.config, &context.scope, record("new"));
        assert_eq!(names(&fixture, &context, "stored"), Err(503));
        // Its own read fails too: it reports that and holds nothing in memory.
        assert_eq!(grant().map_err(|e| e.status()), Err(503));
        grant().unwrap();
        for job in ["stored", "new"] {
            assert_eq!(names(&fixture, &context, job), Ok(vec![job.to_string()]));
        }
    }

    #[test]
    fn a_record_that_does_not_parse_is_logged_and_the_others_still_grant() {
        // In a process of its own, so that its stderr can be read.
        const CHILD: &str = "CAOS_TEST_CORRUPT_RECORD";
        if std::env::var_os(CHILD).is_none() {
            let test = "secrets::tests::\
                        a_record_that_does_not_parse_is_logged_and_the_others_still_grant";
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([test, "--exact", "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);
            let stderr = String::from_utf8_lossy(&child.stderr);
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{stdout}{stderr}"
            );
            assert!(
                stderr.contains("secrets: skipping entry 1 of caos:secrets:records:"),
                "{stderr}"
            );
            assert!(stderr.contains("Data error at line 1"), "{stderr}");
            assert!(!stderr.contains("record-contents"), "{stderr}");
            return;
        }
        let (fixture, context) = stored_grant(|_| None);
        // A string where a record belongs: serde's message would quote it.
        let corrupt = "\"record-contents\"".to_string();
        list_append_many(
            &fixture.config.redis_addr,
            &[(records_key(&context.scope), corrupt)],
        )
        .unwrap();
        assert_eq!(
            names(&fixture, &context, "stored"),
            Ok(vec!["stored".to_string()])
        );
        assert_eq!(names(&fixture, &context, "other"), Ok(Vec::new()));
    }

    #[test]
    fn a_request_counts_against_its_secret_holding_keys_or_else_all_it_named() {
        let named = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        let held = named(&["b", "a", "b"]);
        // A key without secrets beside them does not count.
        assert_eq!(
            clients_of(&held, &named(&["b", "made-up", "a"])),
            ["a", "b"]
        );
        // Keys without secrets still name a caller.
        assert_eq!(clients_of(&[], &named(&["empty"])), ["empty"]);
    }
}
