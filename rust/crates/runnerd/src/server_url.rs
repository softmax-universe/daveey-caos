//! Where `--backend=macos` gets the server it talks to.
//!
//! Three spellings, resolved here so `main` sees one `http(s)://` URL:
//!
//! * `CAOS_SERVER_URL=http://host:port` (or `https://`) -- used as is.
//! * `CAOS_SERVER_URL=caos://<ticket>` -- a ticket. runnerd cannot dial one, and
//!   `minreq` and every worker it starts can only dial HTTP, so a
//!   [`caos_iroh::LoopbackBridge`] is started in-process and the URL becomes
//!   `http://127.0.0.1:<port>`. The runner token rides through the bridge as
//!   `Authorization: Bearer`, so workers (which receive the URL and no token)
//!   reach the server too.
//! * `CAOS_SERVER_URL_FILE=<path>` -- the URL is the first line of that file.
//!   This is what replaces a separate tunnel LaunchAgent: `caos-iroh listen
//!   --url-file` writes the file, runnerd waits for it. The file wins over
//!   `CAOS_SERVER_URL`, because it is the more specific of the two.
//!
//! `CAOS_SERVER_KEY_FILE=<path>` goes with a ticket: the bridge keeps its iroh key
//! there (created 0600 on first use) and so has the same id each time, for a
//! server that lets in only the clients it knows (`caos_iroh::known`).
//!
//! The file may itself hold a `caos://` ticket, which is the normal case for a
//! runner host: the ticket is written once at install time and never changes
//! shape, so there is nothing to keep in sync with a port.

use std::path::Path;
use std::time::{Duration, Instant};

/// How long to wait for `CAOS_SERVER_URL_FILE` to appear and be non-empty.
/// launchd starts this process and a sibling that writes the file at about the
/// same time, so a short wait is the ordinary case.
const FILE_WAIT: Duration = Duration::from_secs(60);
const FILE_POLL: Duration = Duration::from_millis(250);

/// What the server URL resolved to.
pub(crate) struct Resolved {
    /// An `http://` or `https://` URL every worker can dial.
    pub(crate) url: String,
    /// Keeps a ticket's loopback bridge alive for as long as runnerd runs.
    pub(crate) _bridge: Option<Bridge>,
}

/// The runtime that owns a bridge's accept loop, with the bridge itself.
pub(crate) struct Bridge {
    _bridge: caos_iroh::LoopbackBridge,
    _runtime: tokio::runtime::Runtime,
}

/// Read the URL from a file, waiting up to `wait` for it to hold one.
pub(crate) fn read_url_file(path: &Path, wait: Duration) -> Result<String, String> {
    let deadline = Instant::now() + wait;
    loop {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                if let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty()) {
                    return Ok(line.to_string());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "reading CAOS_SERVER_URL_FILE {}: {e}",
                    path.display()
                ))
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "CAOS_SERVER_URL_FILE {} did not appear with a URL in it within {}s",
                path.display(),
                wait.as_secs()
            ));
        }
        std::thread::sleep(FILE_POLL);
    }
}

/// Pick the raw URL: the file when one is named, else the variable, else the
/// default.
pub(crate) fn raw_url(
    url_file: Option<&str>,
    env_url: Option<&str>,
    default: &str,
    wait: Duration,
) -> Result<String, String> {
    if let Some(path) = url_file.map(str::trim).filter(|p| !p.is_empty()) {
        return read_url_file(Path::new(path), wait);
    }
    Ok(env_url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or(default)
        .to_string())
}

/// Resolve the raw URL into one workers can dial, starting a bridge for a ticket.
pub(crate) fn resolve(
    url_file: Option<&str>,
    env_url: Option<&str>,
    default: &str,
    token: Option<&str>,
    key_file: Option<&str>,
) -> Result<Resolved, String> {
    let raw = raw_url(url_file, env_url, default, FILE_WAIT)?;
    if !caos_iroh::is_caos_url(&raw) {
        return Ok(Resolved {
            url: raw,
            _bridge: None,
        });
    }
    let ticket = caos_iroh::Ticket::parse(&raw)?;
    let key = key_file
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(|path| caos_iroh::load_or_create_secret(Path::new(path)))
        .transpose()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("starting a runtime for the caos:// bridge: {e}"))?;
    let bridge = runtime.block_on(caos_iroh::LoopbackBridge::bind_addr(
        ticket,
        (std::net::Ipv4Addr::LOCALHOST, 0).into(),
        token.map(str::to_string),
        key,
    ))?;
    let url = bridge.url();
    eprintln!("caos-runnerd: serving a caos:// ticket as {url}");
    Ok(Resolved {
        url,
        _bridge: Some(Bridge {
            _bridge: bridge,
            _runtime: runtime,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("runnerd-url-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_file_wins_over_the_variable() {
        let dir = scratch("wins");
        let file = dir.join("url");
        std::fs::write(&file, "\n  http://127.0.0.1:5555  \nignored\n").unwrap();
        let got = raw_url(
            file.to_str(),
            Some("http://elsewhere"),
            "http://default",
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(got, "http://127.0.0.1:5555");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_file_the_variable_then_the_default() {
        let wait = Duration::from_millis(10);
        assert_eq!(
            raw_url(None, Some("http://a"), "http://d", wait).unwrap(),
            "http://a"
        );
        assert_eq!(raw_url(None, None, "http://d", wait).unwrap(), "http://d");
        assert_eq!(
            raw_url(Some("  "), Some("  "), "http://d", wait).unwrap(),
            "http://d"
        );
    }

    #[test]
    fn a_missing_file_is_waited_for_then_an_error() {
        let dir = scratch("missing");
        let file = dir.join("never");
        let err = read_url_file(&file, Duration::from_millis(300)).unwrap_err();
        assert!(err.contains("did not appear"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_appears_late_is_picked_up() {
        let dir = scratch("late");
        let file = dir.join("url");
        let writer = file.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            std::fs::write(&writer, "http://127.0.0.1:1234\n").unwrap();
        });
        let got = read_url_file(&file, Duration::from_secs(10)).unwrap();
        handle.join().unwrap();
        assert_eq!(got, "http://127.0.0.1:1234");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_file_is_not_a_url() {
        let dir = scratch("empty");
        let file = dir.join("url");
        std::fs::write(&file, "  \n\n").unwrap();
        assert!(read_url_file(&file, Duration::from_millis(300)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plain_url_needs_no_bridge() {
        let resolved =
            resolve(None, Some("http://127.0.0.1:19090"), "http://d", None, None).unwrap();
        assert_eq!(resolved.url, "http://127.0.0.1:19090");
        assert!(resolved._bridge.is_none());
    }

    #[test]
    fn a_bad_ticket_is_refused_up_front() {
        let err = resolve(None, Some("caos://not-a-ticket"), "http://d", None, None)
            .err()
            .expect("refused");
        assert!(err.contains("invalid endpoint ticket"), "{err}");
    }

    #[test]
    fn a_key_file_is_created_once_and_kept() {
        let dir = scratch("key");
        let file = dir.join("state").join("key");
        let url = caos_iroh::Ticket::for_secret_bytes(&[9u8; 32]).to_url();
        let start = || resolve(None, Some(&url), "http://d", None, file.to_str()).unwrap();
        drop(start());
        let first = std::fs::read_to_string(&file).unwrap();
        drop(start());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), first);
        std::fs::write(&file, "not a key").unwrap();
        assert!(resolve(None, Some(&url), "http://d", None, file.to_str()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_ticket_becomes_a_loopback_url() {
        // A ticket for a key nobody holds: binding the bridge dials nothing (the
        // connection is made by the first request).
        let url = caos_iroh::Ticket::for_secret_bytes(&[9u8; 32]).to_url();
        let resolved = resolve(None, Some(&url), "http://d", Some("tok"), None).unwrap();
        assert!(
            resolved.url.starts_with("http://127.0.0.1:"),
            "{}",
            resolved.url
        );
        assert!(resolved._bridge.is_some());
    }
}
