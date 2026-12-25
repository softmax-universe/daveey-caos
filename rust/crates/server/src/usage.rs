//! What each SecretReaderKey's work has used: jobs started and runner seconds
//! (spec/usage.md).
//!
//! Not in `/metrics`, which never names anything. A key is a credential, so it
//! is named by its digest, as the blacklist names it, and `GET /usage` answers
//! only about the keys the caller presents: whoever holds a key may know what
//! it used, and nobody can list the others.
//!
//! The counts live in the rendezvous state, under the lock that already guards
//! every change they follow, so counting does no I/O and cannot hold up a
//! dispatch. Like the counters in `/metrics` they begin at zero when the server
//! starts, and `since` says when that was.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::HttpError;

/// What one key's jobs have used since counting began.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Totals {
    jobs_started: u64,
    runner_time: Duration,
}

/// One of a key's jobs that is not finished: running for this long, or waiting.
pub(crate) enum Live {
    Running(Duration),
    Waiting,
}

/// The totals of every key whose jobs a runner has taken, by digest.
pub(crate) struct Ledger {
    since: SystemTime,
    keys: HashMap<String, Totals>,
}

impl Default for Ledger {
    fn default() -> Self {
        Ledger {
            since: SystemTime::now(),
            keys: HashMap::new(),
        }
    }
}

impl Ledger {
    /// A runner took a job of `digests` for the first time.
    pub(crate) fn started(&mut self, digests: &[String]) {
        for digest in digests {
            self.keys.entry(digest.clone()).or_default().jobs_started += 1;
        }
    }

    /// A runner held a job of `digests` for `time`, however that ended.
    pub(crate) fn ran(&mut self, digests: &[String], time: Duration) {
        for digest in digests {
            self.keys.entry(digest.clone()).or_default().runner_time += time;
        }
    }

    /// `GET /usage`'s answer: one entry per digest asked about, in that order.
    /// `live` lists the unfinished jobs, each with the digests it counts for; a
    /// running one's time so far is in `runner_seconds`.
    pub(crate) fn report<'a>(
        &self,
        digests: &[String],
        live: impl Iterator<Item = (&'a [String], Live)>,
    ) -> serde_json::Value {
        let mut rows: Vec<(Totals, u64, u64)> = digests
            .iter()
            .map(|digest| (self.keys.get(digest).copied().unwrap_or_default(), 0, 0))
            .collect();
        for (owners, job) in live {
            for (digest, (totals, running, waiting)) in digests.iter().zip(&mut rows) {
                if !owners.contains(digest) {
                    continue;
                }
                match job {
                    Live::Running(so_far) => {
                        totals.runner_time += so_far;
                        *running += 1;
                    }
                    Live::Waiting => *waiting += 1,
                }
            }
        }
        let keys: Vec<serde_json::Value> = digests
            .iter()
            .zip(rows)
            .map(|(digest, (totals, running, waiting))| {
                serde_json::json!({
                    "key": digest,
                    "jobs_started": totals.jobs_started,
                    "runner_seconds": totals.runner_time.as_secs_f64(),
                    "jobs_running": running,
                    "jobs_waiting": waiting,
                })
            })
            .collect();
        let since = self
            .since
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        serde_json::json!({ "since": since, "keys": keys })
    }
}

/// `GET /usage`: what the keys in `readers` (the `X-Caos-Secret-Readers`
/// header) have used. A key with no work yet reads as zeros. A blocked key is
/// answered too: a block stops work, not reading what was used.
pub(crate) fn endpoint(readers: &str) -> Result<Vec<u8>, HttpError> {
    let keys: Vec<&str> = readers.split_whitespace().collect();
    if keys.is_empty() {
        return Err(HttpError::new(
            400,
            format!(
                "name the keys to report on in {}",
                caos_world::secrets::READERS_HEADER
            ),
        ));
    }
    // The key itself stays out of the message: it is a credential.
    if !keys
        .iter()
        .all(|key| caos_world::secrets::is_reader_key(key))
    {
        return Err(HttpError::new(
            400,
            format!(
                "{} holds something that is not a SecretReaderKey",
                caos_world::secrets::READERS_HEADER
            ),
        ));
    }
    let digests = crate::blacklist::key_digests(keys);
    Ok(crate::runner::usage(&digests).to_string().into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_names_only_the_keys_asked_about() {
        let mut ledger = Ledger::default();
        let (a, b) = ("a".to_string(), "b".to_string());
        ledger.started(&[a.clone(), b.clone()]);
        ledger.ran(&[a.clone(), b.clone()], Duration::from_secs(2));
        ledger.started(std::slice::from_ref(&b));

        let live = [
            (
                std::slice::from_ref(&b),
                Live::Running(Duration::from_secs(3)),
            ),
            (std::slice::from_ref(&b), Live::Waiting),
        ];
        let report = ledger.report(&[a.clone(), "never-seen".to_string()], live.into_iter());
        assert_eq!(
            report["keys"],
            serde_json::json!([
                {"key": "a", "jobs_started": 1, "runner_seconds": 2.0,
                 "jobs_running": 0, "jobs_waiting": 0},
                {"key": "never-seen", "jobs_started": 0, "runner_seconds": 0.0,
                 "jobs_running": 0, "jobs_waiting": 0},
            ])
        );

        let live = [
            (
                std::slice::from_ref(&b),
                Live::Running(Duration::from_secs(3)),
            ),
            (std::slice::from_ref(&b), Live::Waiting),
        ];
        let report = ledger.report(std::slice::from_ref(&b), live.into_iter());
        assert_eq!(
            report["keys"],
            serde_json::json!([
                {"key": "b", "jobs_started": 2, "runner_seconds": 5.0,
                 "jobs_running": 1, "jobs_waiting": 1},
            ])
        );
    }

    /// Through the route itself: another key's work is not in the answer, not
    /// even as a digest or a count.
    #[test]
    fn a_caller_sees_only_the_keys_it_presents() {
        let (mine, other) = ("5a".repeat(32), "5b".repeat(32));
        let answer = endpoint(&mine).unwrap();
        let answer: serde_json::Value = serde_json::from_slice(&answer).unwrap();
        let keys = answer["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0]["key"], crate::blacklist::key_digest(&mine));
        assert!(answer["since"].as_u64().unwrap() > 0);
        let fields: Vec<&String> = answer.as_object().unwrap().keys().collect();
        assert_eq!(fields, ["keys", "since"]);
        assert!(!answer
            .to_string()
            .contains(&crate::blacklist::key_digest(&other)));
        // Its digest does not stand in for a key's holder: it is a key of its own.
        let by_digest = endpoint(&crate::blacklist::key_digest(&other)).unwrap();
        assert!(!String::from_utf8(by_digest)
            .unwrap()
            .contains(&crate::blacklist::key_digest(&other)));
    }

    #[test]
    fn a_request_must_name_keys_and_a_bad_one_is_not_repeated() {
        assert_eq!(endpoint(" ").unwrap_err().status(), 400);
        let error = endpoint("not-a-key").unwrap_err();
        assert_eq!(error.status(), 400);
        assert!(!error.message().contains("not-a-key"));
    }
}
