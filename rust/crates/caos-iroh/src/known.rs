//! The list of known clients: which endpoint ids a listener lets in.
//!
//! A ticket says how to reach a server, and whoever holds it gets in. This is the
//! narrower rule for a ticket that a few lasting machines share (`caos-iroh serve
//! --known-clients <file>`): a client also has to hold the private key of an id on
//! the list. Iroh proves the id in the handshake, so a leaked ticket is useless
//! without such a key, and one machine is shut out by taking its line away.
//!
//! One client per line, `#` comments and blank lines ignored:
//!
//! ```text
//! <endpoint id> <name>    the name is what the log calls it
//! ```
//!
//! `caos-iroh id --key-file <path>` prints a machine's id.
//!
//! The file is read again whenever it changes and checked at every connection AND
//! every stream, so an edit counts from the next request without a restart.
//!
//! **A list that cannot be read lets nobody in**, and so does one with a line that
//! does not parse: skipping the line would hide the mistake, and ignoring the list
//! would open the door. Write the file elsewhere and `mv` it into place.
//!
//! # What a refused client sees
//!
//! [`REFUSED`] as a QUIC application error code, never only a text, so that it can
//! tell "refused" from "the server is gone":
//!
//! * the CONNECTION is closed with it when nothing is running on the connection,
//!   which is always so for a client that was not on the list when it connected;
//! * otherwise the new STREAM is reset and stopped with it, and what already runs
//!   on the connection finishes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use iroh::endpoint::{ConnectionError, ReadError, WriteError};
use iroh::EndpointId;

/// The application error code a refused client gets, on its connection or on a
/// stream. PART OF THE PROTOCOL: clients outside this repository match on it.
pub const REFUSED: u32 = 403;

/// How many unknown ids are remembered as already logged. A client without a key
/// file has a new id each time, so the set has to end somewhere.
const LOGGED_MAX: usize = 4096;

/// Whom a listener lets in.
#[derive(Default)]
pub enum Admission {
    /// Everyone with the ticket. The default.
    #[default]
    Everyone,
    /// Everyone, but an id that is not on the list is logged. For finding out who
    /// would be shut out before anyone is.
    Report(KnownClients),
    /// Only the ids on the list.
    Enforce(KnownClients),
}

impl Admission {
    /// Whether `id` may go on, as the list stands now.
    pub fn admits(&self, id: &EndpointId) -> bool {
        match self {
            Admission::Everyone => true,
            Admission::Report(known) => {
                if let Err(reason) = known.check(id) {
                    if known.first_time(id) {
                        eprintln!("caos-iroh: would refuse {id}: {reason}");
                    }
                }
                true
            }
            Admission::Enforce(known) => match known.check(id) {
                Ok(_) => true,
                Err(reason) => {
                    eprintln!("caos-iroh: refused {id}: {reason}");
                    false
                }
            },
        }
    }

    /// The name the list has for `id`, for the log.
    pub fn name(&self, id: &EndpointId) -> Option<String> {
        match self {
            Admission::Everyone => None,
            Admission::Report(known) | Admission::Enforce(known) => known.check(id).ok(),
        }
    }
}

/// What tells one version of the file from the next. The inode is in it because
/// `mv` can put a file of the same length and time in place.
type Stamp = (SystemTime, u64, u64);

struct Loaded {
    /// `None` when the file could not be looked at.
    stamp: Option<Stamp>,
    parsed: Result<HashMap<EndpointId, String>, String>,
}

/// The list, as last read.
pub struct KnownClients {
    path: PathBuf,
    loaded: Mutex<Option<Loaded>>,
    logged: Mutex<HashSet<EndpointId>>,
}

impl KnownClients {
    /// The list at `path`. Reading it can fail without this failing: a listener
    /// that did not start would take its whole stack down over a typo, where one
    /// that refuses everybody says why and is mended by an edit.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let known = Self {
            path: path.into(),
            loaded: Mutex::new(None),
            logged: Mutex::default(),
        };
        known.with_list(|_| ());
        known
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The name of the client `id` is, or why it is not let in.
    fn check(&self, id: &EndpointId) -> Result<String, String> {
        self.with_list(|parsed| match parsed {
            Ok(clients) => clients
                .get(id)
                .cloned()
                .ok_or_else(|| format!("not on the list {}", self.path.display())),
            Err(error) => Err(format!("the list is unusable: {error}")),
        })
    }

    fn first_time(&self, id: &EndpointId) -> bool {
        let mut logged = self.logged.lock().expect("logged ids");
        if logged.len() >= LOGGED_MAX {
            logged.clear();
        }
        logged.insert(*id)
    }

    /// Look at the list as it is now, reading it again if it changed.
    fn with_list<T>(
        &self,
        look: impl FnOnce(&Result<HashMap<EndpointId, String>, String>) -> T,
    ) -> T {
        let stamp = stamp(&self.path);
        let mut loaded = self.loaded.lock().expect("known clients");
        let current = match loaded.take() {
            // An unreadable file is read again every time: nothing says when it
            // becomes readable.
            Some(last) if last.stamp.is_some() && last.stamp == stamp => last,
            last => {
                let parsed = read(&self.path);
                // Once per change, not once per request.
                if last.is_none_or(|last| last.stamp != stamp || last.parsed != parsed) {
                    match &parsed {
                        Ok(clients) => eprintln!(
                            "caos-iroh: {} known clients in {}",
                            clients.len(),
                            self.path.display()
                        ),
                        Err(error) => eprintln!("caos-iroh: known clients: {error}"),
                    }
                }
                Loaded { stamp, parsed }
            }
        };
        let answer = look(&current.parsed);
        *loaded = Some(current);
        answer
    }
}

fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;

    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len(), meta.ino()))
}

fn read(path: &Path) -> Result<HashMap<EndpointId, String>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    parse(&text).map_err(|e| format!("{} {e}", path.display()))
}

fn parse(text: &str) -> Result<HashMap<EndpointId, String>, String> {
    let mut clients = HashMap::new();
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let (id, name) = match line.split_whitespace().collect::<Vec<_>>()[..] {
            [id, name] => (id, name),
            _ => return Err(format!("line {number}: want `<endpoint id> <name>`")),
        };
        let id: EndpointId = id
            .parse()
            .map_err(|e| format!("line {number}: {id:?} is not an endpoint id: {e}"))?;
        if clients.insert(id, name.to_string()).is_some() {
            return Err(format!("line {number}: {id} is on the list twice"));
        }
    }
    Ok(clients)
}

/// Whether a connection ended because the server refused this client.
pub fn is_refusal(error: &ConnectionError) -> bool {
    matches!(error, ConnectionError::ApplicationClosed(close) if close.error_code == REFUSED.into())
}

/// The same question about an error from reading or writing a stream, where the
/// code can sit on the stream or on the connection under it.
pub(crate) fn is_refused_io(error: &std::io::Error) -> bool {
    let Some(inner) = error.get_ref() else {
        return false;
    };
    if let Some(error) = inner.downcast_ref::<ReadError>() {
        return match error {
            ReadError::Reset(code) => *code == REFUSED.into(),
            ReadError::ConnectionLost(error) => is_refusal(error),
            ReadError::ClosedStream | ReadError::ZeroRttRejected => false,
        };
    }
    match inner.downcast_ref::<WriteError>() {
        Some(WriteError::Stopped(code)) => *code == REFUSED.into(),
        Some(WriteError::ConnectionLost(error)) => is_refusal(error),
        Some(WriteError::ClosedStream | WriteError::ZeroRttRejected) | None => false,
    }
}

/// Say what a stream error means when it is a refusal, and what it is otherwise.
pub(crate) fn describe_io(error: std::io::Error) -> String {
    if is_refused_io(&error) {
        return refusal_message();
    }
    error.to_string()
}

pub(crate) fn refusal_message() -> String {
    format!("the server refused this client: its id is not on the server's list (code {REFUSED})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn id(seed: u8) -> EndpointId {
        SecretKey::from_bytes(&[seed; 32]).public()
    }

    #[test]
    fn a_list_names_its_clients() {
        let text = format!("# ours\n\n{} mini-1\n{}\tcogora # hub\n", id(1), id(2));
        let clients = parse(&text).unwrap();
        assert_eq!(clients.len(), 2);
        assert_eq!(clients[&id(1)], "mini-1");
        assert_eq!(clients[&id(2)], "cogora");
        assert!(parse("").unwrap().is_empty());
    }

    #[test]
    fn a_bad_line_spoils_the_whole_list() {
        let good = format!("{} mini-1\n", id(1));
        for bad in [
            "nonsense mini-2".to_string(),
            id(2).to_string(),
            format!("{} two words", id(2)),
            format!("{} again", id(1)),
        ] {
            let error = parse(&format!("{good}{bad}\n")).unwrap_err();
            assert!(error.starts_with("line 2: "), "{error}");
        }
    }

    #[test]
    fn an_edit_counts_at_once_and_a_broken_list_admits_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known");
        let put = |text: &str| {
            std::fs::write(path.with_extension("new"), text).unwrap();
            std::fs::rename(path.with_extension("new"), &path).unwrap();
        };
        let list = Admission::Enforce(KnownClients::new(&path));
        assert!(!list.admits(&id(1)), "no file");
        put(&format!("{} one\n", id(1)));
        assert!(list.admits(&id(1)));
        assert_eq!(list.name(&id(1)).as_deref(), Some("one"));
        assert!(!list.admits(&id(2)));
        // The same length as before.
        put(&format!("{} two\n", id(2)));
        assert!(!list.admits(&id(1)));
        assert!(list.admits(&id(2)));
        put(&format!("{} two\noops\n", id(2)));
        assert!(!list.admits(&id(2)), "a bad line");
        put(&format!("{} two\n", id(2)));
        assert!(list.admits(&id(2)));
        std::fs::remove_file(&path).unwrap();
        assert!(!list.admits(&id(2)), "the file is gone");
    }

    #[test]
    fn reporting_and_the_default_admit_everybody() {
        let dir = tempfile::tempdir().unwrap();
        let report = Admission::Report(KnownClients::new(dir.path().join("none")));
        assert!(report.admits(&id(1)));
        assert_eq!(report.name(&id(1)), None);
        assert!(Admission::default().admits(&id(1)));
    }
}
