//! The `--runner-only` filter: a single-request HTTP/1.1 gate in front of the
//! server's port.
//!
//! A ticket from `caos-iroh serve` reaches EVERYTHING the server serves, which
//! includes `/mcp` (run tools as the caller) and `/secrets/push`. That is right
//! for a client, who holds the ticket as they would a password. It is wrong for a
//! runner on someone else's machine, which needs the job queue and the objects
//! and nothing else. `serve --runner-only` is the ticket for that machine.
//!
//! # What it does
//!
//! Each stream carries ONE request. The listener reads the request head, and if
//! the method and path are on the [`allowed`] list it connects to the backend,
//! writes the head (rewritten to `Connection: close`) and the bytes already read
//! behind it, and splices the rest. Anything else is answered `403` here and the
//! backend never sees a byte.
//!
//! # Why one request, and why `Connection: close`
//!
//! The check is on the FIRST request of a stream, so a second one riding the
//! same TCP connection (keep-alive, or pipelined behind the first) would skip it.
//! Rewriting the head to `Connection: close` makes the server end the connection
//! after the one response, and refusing a head that frames its body in any way
//! this filter does not understand (`Transfer-Encoding`, a repeated or malformed
//! `Content-Length`) means the server and the filter cannot disagree about where
//! the first request ends and a smuggled second one begins.
//!
//! The one body shape allowed is a plain `Content-Length`. Git's smart HTTP can
//! send a chunked request body for a large push, which this refuses with `411`;
//! git falls back to a buffered, length-framed POST when the server asks for it,
//! and a runner pushes through `/object/` anyway.

/// Why a request was not let through, as the HTTP status and reason to answer.
#[derive(Debug, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    pub reason: &'static str,
    pub message: String,
}

impl Refusal {
    fn new(status: u16, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            message: message.into(),
        }
    }

    /// The whole HTTP response for this refusal.
    pub fn to_response(&self) -> Vec<u8> {
        let body = format!("caos-iroh: {}\n", self.message);
        format!(
            "HTTP/1.1 {} {}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            self.status,
            self.reason,
            body.len()
        )
        .into_bytes()
    }
}

/// The longest request head accepted. Same bound, and same reason, as the
/// bridge's.
pub const MAX_HEAD: usize = 64 * 1024;

/// The largest request body a runner ticket may send, by `Content-Length`.
///
/// A runner pushes one object per request and a result is JSON, so nothing
/// legitimate is near this; the bound is what stops a ticket holder from holding
/// a backend connection open for a body it declares to be enormous.
pub const MAX_BODY: usize = 1 << 30;

/// The largest `POST /git/import` or `/git/push` body: the server's own bound for
/// both (`server/src/remote_git.rs`). The listener holds it in memory.
pub const MAX_GIT_BODY: usize = 16 * 1024;

/// Where a runner ticket may import from and push to. The SERVER makes these
/// connections, from inside its network, so a ticket on someone else's machine
/// must not choose the host.
const GIT_REMOTE: &str = "https://github.com/";

/// How long a stream may take to deliver a complete request head. A real head
/// arrives in one round trip; this is what stops a slow-loris from holding a
/// task open for ever by dribbling one.
pub const HEAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a stream may be silent while its declared body is still owed. Idle
/// time, not total time: a large body on a slow link keeps resetting it.
pub const BODY_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Is `method path` something a runner and its workers may ask for?
///
/// A query string is not part of the decision: only the path is. `..` anywhere in
/// the path is refused outright, because the server's own routing is the thing
/// being gated and a path this function reads one way and the server another
/// would be a hole. So is a `%` (a percent-encoded `.` or `/` is a path this
/// function would read literally and a lenient router might decode), a `\`, and
/// any control character.
///
/// THE LIST IS THE SERVER'S ROUTE TABLE, narrowed. `server/src/main.rs` (`handle`
/// and `route`) and `server/src/git.rs` (`is_git_path`) are where each entry comes
/// from, and `tests::every_entry_is_a_route_the_server_has` pins the pairs a
/// runner and its workers use. Left out on purpose, because only a client needs
/// them: `/mcp`, `/metrics`, `/start`, `/wait/`, `/result/`, `/submit`, `/version`,
/// `/resolve-image` and `/secrets/*`.
///
/// `POST /git/import` and `/git/push` are what `caos import-git` and `push-git` call
/// from a job (`std/github`). Their bodies are checked too, by [`GitCall::check`]:
/// only github.com.
///
/// `GET /runner/pools` is how a runner machine sees that the others can do its work
/// and it may leave (`prod/runner-fork`). The server wants the runner token for it.
///
/// `GET /usage` is the one entry a runner does not call. Cogora sends its jobs with
/// this ticket and reads what each owner's key used; the server answers only about
/// the keys the request presents.
pub fn allowed(method: &str, target: &str) -> bool {
    let path = target.split(['?', '#']).next().unwrap_or("");
    if !path.starts_with('/')
        || path.contains("..")
        || path.contains("//")
        || path.contains(['%', '\\'])
        || path.chars().any(|c| c.is_control() || c == ' ')
    {
        return false;
    }
    match method {
        "GET" => {
            path == "/ref"
                || path == "/run"
                || path == "/eval"
                || path == "/info/refs"
                || path == "/usage"
                || path == "/runner/pools"
                || path.strip_prefix("/object/").is_some_and(|h| !h.is_empty())
                || path.strip_prefix("/status/").is_some_and(|h| !h.is_empty())
                || path.starts_with("/eval/")
        }
        "HEAD" => path
            .strip_prefix("/object/")
            .is_some_and(|hash| !hash.is_empty()),
        "POST" => {
            matches!(
                path,
                "/runner/poll"
                    | "/runner/result"
                    | "/runner/lease"
                    | "/object"
                    | "/object/"
                    | "/objects"
                    | "/read"
                    | "/ref"
                    | "/sub-run"
                    | "/trace/child"
                    | "/trace/phase"
                    | "/git-upload-pack"
                    | "/git-receive-pack"
                    | "/git/push"
                    | "/git/import"
            ) || path.starts_with("/eval/")
        }
        _ => false,
    }
}

/// A request head that has been checked, and the bytes to send the backend.
#[derive(Debug)]
pub struct Admitted {
    /// The head, rewritten to `Connection: close`, ending in the blank line.
    pub head: Vec<u8>,
    /// How many body bytes follow, per `Content-Length` (0 if absent).
    pub content_length: usize,
    /// Set if [`GitCall::check`] must pass on the body before the backend sees
    /// anything of the request.
    pub git: Option<GitCall>,
}

/// A request that makes the server connect to a Git host its body names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitCall {
    Import,
    Push,
}

impl GitCall {
    fn of(method: &str, target: &str) -> Option<Self> {
        match (method, target.split(['?', '#']).next()) {
            ("POST", Some("/git/import")) => Some(Self::Import),
            ("POST", Some("/git/push")) => Some(Self::Push),
            _ => None,
        }
    }

    /// Is this a body a runner ticket may send? A repeated key is refused here as
    /// the server refuses it, so both read the same host. Keys that name no host
    /// are the server's to check.
    pub fn check(self, body: &[u8]) -> Result<(), Refusal> {
        #[derive(serde::Deserialize)]
        struct Import {
            source: String,
        }
        #[derive(serde::Deserialize)]
        struct Push {
            destination: String,
        }
        let remote = match self {
            Self::Import => serde_json::from_slice(body).map(|b: Import| b.source),
            Self::Push => serde_json::from_slice(body).map(|b: Push| b.destination),
        }
        .map_err(|_| Refusal::new(400, "Bad Request", "invalid Git request"))?;
        if !remote.starts_with(GIT_REMOTE) {
            // The remote is not repeated: it is the peer's, and goes to the log.
            return Err(Refusal::new(
                403,
                "Forbidden",
                format!("a runner ticket may import from and push to {GIT_REMOTE} only"),
            ));
        }
        Ok(())
    }
}

/// Offset just past the blank line ending the head, if the head is complete.
pub fn head_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| at + 4)
}

/// Check a COMPLETE request head (`raw[..head_end]`) against the runner-only
/// rules and rewrite it for the backend.
pub fn admit(head: &[u8]) -> Result<Admitted, Refusal> {
    let text = std::str::from_utf8(head)
        .map_err(|_| Refusal::new(400, "Bad Request", "the request head is not UTF-8"))?;
    // The head is CRLF-framed and nothing else. A bare `\n` or `\r` (or a NUL)
    // inside a line is how a header is hidden from this parser and found by a
    // lenient one that splits on `\n` alone, so: any `\r` or `\n` not part of a
    // `\r\n` pair, and any NUL, refuses the whole head.
    let bytes = text.as_bytes();
    for (at, &byte) in bytes.iter().enumerate() {
        let bad = match byte {
            0 => true,
            b'\r' => bytes.get(at + 1) != Some(&b'\n'),
            b'\n' => at == 0 || bytes[at - 1] != b'\r',
            _ => false,
        };
        if bad {
            return Err(Refusal::new(
                400,
                "Bad Request",
                "the request head has a bare CR, bare LF or NUL",
            ));
        }
    }
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let (method, target, version) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(m), Some(t), Some(v), None) if !m.is_empty() && !t.is_empty() => (m, t, v),
        _ => {
            return Err(Refusal::new(
                400,
                "Bad Request",
                format!("malformed request line {request_line:?}"),
            ))
        }
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(Refusal::new(
            400,
            "Bad Request",
            format!("unsupported HTTP version {version:?}"),
        ));
    }
    if !allowed(method, target) {
        return Err(Refusal::new(
            403,
            "Forbidden",
            format!("{method} {target} is not available on a runner ticket"),
        ));
    }

    let mut content_length: Option<usize> = None;
    let mut out = String::with_capacity(head.len() + 24);
    out.push_str(request_line);
    out.push_str("\r\n");
    for line in lines {
        if line.is_empty() {
            continue;
        }
        // A folded header (obs-fold) would let a name hide on a continuation line.
        if line.starts_with([' ', '\t']) {
            return Err(Refusal::new(
                400,
                "Bad Request",
                "a folded header line is not accepted",
            ));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(Refusal::new(
                400,
                "Bad Request",
                format!("malformed header line {line:?}"),
            ));
        };
        // A header NAME is a token: no whitespace before the colon (a server
        // that trims it and this parser disagree about which header it is), and
        // nothing empty.
        if name.is_empty() || name.contains(|c: char| c.is_whitespace() || c.is_control()) {
            return Err(Refusal::new(
                400,
                "Bad Request",
                format!("malformed header name {name:?}"),
            ));
        }
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(Refusal::new(
                411,
                "Length Required",
                "a request body must be framed by Content-Length, not Transfer-Encoding",
            ));
        }
        if name.eq_ignore_ascii_case("upgrade") {
            return Err(Refusal::new(400, "Bad Request", "Upgrade is not accepted"));
        }
        if name.eq_ignore_ascii_case("content-length") {
            let length = value
                .parse::<usize>()
                .ok()
                .filter(|_| value.bytes().all(|b| b.is_ascii_digit()))
                .ok_or_else(|| {
                    Refusal::new(400, "Bad Request", format!("bad Content-Length {value:?}"))
                })?;
            if length > MAX_BODY {
                return Err(Refusal::new(
                    413,
                    "Payload Too Large",
                    format!("a request body over {MAX_BODY} bytes"),
                ));
            }
            if content_length.replace(length).is_some() {
                return Err(Refusal::new(
                    400,
                    "Bad Request",
                    "more than one Content-Length",
                ));
            }
        }
        // Dropped, and replaced below: the one connection header the backend sees.
        if name.eq_ignore_ascii_case("connection") || name.eq_ignore_ascii_case("keep-alive") {
            continue;
        }
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push_str("\r\n");
    }
    out.push_str("Connection: close\r\n\r\n");
    let content_length = content_length.unwrap_or(0);
    let git = GitCall::of(method, target);
    if git.is_some() && content_length > MAX_GIT_BODY {
        return Err(Refusal::new(
            413,
            "Payload Too Large",
            format!("a Git request over {MAX_GIT_BODY} bytes"),
        ));
    }
    Ok(Admitted {
        head: out.into_bytes(),
        content_length,
        git,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admit_str(raw: &str) -> Result<Admitted, Refusal> {
        let bytes = raw.as_bytes();
        admit(&bytes[..head_end(bytes).expect("a complete head")])
    }

    #[test]
    fn what_a_runner_needs_is_allowed() {
        for (method, path) in [
            ("POST", "/runner/poll"),
            ("POST", "/runner/result"),
            ("POST", "/runner/lease"),
            ("GET", "/object/abc123"),
            ("HEAD", "/object/abc123"),
            ("POST", "/object/"),
            ("POST", "/object"),
            ("POST", "/objects"),
            ("POST", "/read"),
            ("GET", "/info/refs?service=git-upload-pack"),
            ("POST", "/git-upload-pack"),
            ("POST", "/git-receive-pack"),
            ("GET", "/status/abc?all=1"),
            ("GET", "/run?x=1"),
            ("GET", "/eval?root:@@=a"),
            ("POST", "/sub-run"),
            ("POST", "/trace/phase"),
            ("POST", "/trace/child"),
            ("GET", "/ref?name=x"),
            ("POST", "/ref"),
        ] {
            assert!(allowed(method, path), "{method} {path} should be allowed");
        }
    }

    #[test]
    fn what_only_a_client_needs_is_refused() {
        for (method, path) in [
            ("POST", "/mcp"),
            ("GET", "/mcp"),
            ("POST", "/submit"),
            ("POST", "/secrets/push"),
            ("POST", "/secrets/commits"),
            ("GET", "/git/import"),
            ("POST", "/git/import/x"),
            ("POST", "/runner/pools"),
            ("GET", "/runner/pools/x"),
            ("GET", "/"),
            ("DELETE", "/object/abc"),
            ("PUT", "/object/abc"),
            ("GET", "/object/"),
            ("CONNECT", "/runner/poll"),
        ] {
            assert!(!allowed(method, path), "{method} {path} should be refused");
        }
    }

    /// The decision is on the path alone: a query cannot turn a refused path into
    /// an allowed one, or the reverse.
    #[test]
    fn the_query_string_does_not_decide() {
        assert!(!allowed("POST", "/mcp?/runner/poll"));
        assert!(!allowed("POST", "/mcp#/runner/poll"));
        assert!(allowed("POST", "/runner/poll?x=/mcp"));
    }

    #[test]
    fn a_path_that_could_be_read_two_ways_is_refused() {
        assert!(!allowed("GET", "/object/../mcp"));
        assert!(!allowed("POST", "//mcp"));
        assert!(!allowed("POST", "/runner//poll"));
        assert!(!allowed("GET", "object/abc"));
        assert!(!allowed("GET", "http://x/object/abc"));
    }

    #[test]
    fn the_head_is_rewritten_to_connection_close() {
        let admitted = admit_str(
            "POST /runner/poll HTTP/1.1\r\nHost: x\r\nConnection: keep-alive\r\n\
             Keep-Alive: timeout=5\r\nContent-Length: 2\r\n\r\n{}",
        )
        .expect("allowed");
        assert_eq!(admitted.content_length, 2);
        assert_eq!(
            String::from_utf8(admitted.head).unwrap(),
            "POST /runner/poll HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\
             Connection: close\r\n\r\n"
        );
    }

    #[test]
    fn a_refused_path_is_a_403() {
        let refusal = admit_str("POST /mcp HTTP/1.1\r\nHost: x\r\n\r\n").unwrap_err();
        assert_eq!(refusal.status, 403);
        let response = String::from_utf8(refusal.to_response()).unwrap();
        assert!(
            response.starts_with("HTTP/1.1 403 Forbidden\r\n"),
            "{response}"
        );
        assert!(response.contains("/mcp"), "{response}");
    }

    /// The smuggling shapes: anything that makes the filter and the server
    /// disagree about where this request ends.
    #[test]
    fn ambiguous_framing_is_refused() {
        let chunked =
            admit_str("POST /object/ HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap_err();
        assert_eq!(chunked.status, 411);

        let twice =
            admit_str("POST /object/ HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n")
                .unwrap_err();
        assert_eq!(twice.status, 400);

        for bad in ["-1", "+1", "1 2", "0x10", ""] {
            let raw = format!("POST /object/ HTTP/1.1\r\nContent-Length: {bad}\r\n\r\n");
            assert_eq!(admit_str(&raw).unwrap_err().status, 400, "{bad:?}");
        }

        let folded =
            admit_str("POST /object/ HTTP/1.1\r\nX-A: b\r\n Transfer-Encoding: chunked\r\n\r\n")
                .unwrap_err();
        assert_eq!(folded.status, 400);

        let upgrade = admit_str("GET /run HTTP/1.1\r\nUpgrade: websocket\r\n\r\n").unwrap_err();
        assert_eq!(upgrade.status, 400);
    }

    /// Percent-encoding, backslashes and control characters are refused, so a
    /// router that decodes cannot read a path differently from this filter.
    #[test]
    fn an_encoded_or_odd_path_is_refused() {
        for path in [
            "/object/%2e%2e/mcp",
            "/object/%2E%2E%2Fmcp",
            "/runner%2fpoll",
            "/object/a%00b",
            "/object\\..\\mcp",
            "/object/a\tb",
            "/object/a b",
        ] {
            assert!(!allowed("GET", path), "{path:?} should be refused");
            assert!(!allowed("POST", path), "{path:?} should be refused");
        }
    }

    /// Every pair here is a route the server actually has (`server/src/main.rs`
    /// `handle`/`route`, `server/src/git.rs` `is_git_path`), and every route a
    /// runner, its workers or git's helper use is among them. If the server grows
    /// a route a runner needs, this is the list to extend, with the filter.
    #[test]
    fn every_entry_is_a_route_the_server_has() {
        for (method, path) in [
            ("POST", "/runner/poll"),
            ("POST", "/runner/result"),
            ("POST", "/runner/lease"),
            ("GET", "/object/0123abcd"),
            ("HEAD", "/object/0123abcd"),
            ("POST", "/object/"),
            ("POST", "/object"),
            ("GET", "/ref?name=refs/caos/res/x"),
            ("POST", "/ref"),
            ("GET", "/run?x:@@=y"),
            ("GET", "/eval?x"),
            ("GET", "/eval/run"),
            ("POST", "/eval/run"),
            ("GET", "/status/abc"),
            ("GET", "/usage"),
            ("GET", "/runner/pools"),
            ("POST", "/sub-run"),
            ("POST", "/trace/child"),
            ("POST", "/trace/phase"),
            ("POST", "/git/push"),
            ("POST", "/git/import"),
            ("GET", "/info/refs?service=git-upload-pack"),
            ("GET", "/info/refs?service=git-receive-pack"),
            ("POST", "/git-upload-pack"),
            ("POST", "/git-receive-pack"),
        ] {
            assert!(allowed(method, path), "{method} {path}");
        }
        // Routes the server has that only a client needs.
        for (method, path) in [
            ("POST", "/mcp"),
            ("GET", "/metrics"),
            ("POST", "/usage"),
            ("GET", "/usage/x"),
            ("POST", "/start"),
            ("POST", "/start/x"),
            ("GET", "/wait/x"),
            ("GET", "/result/x"),
            ("POST", "/cancel/x"),
            ("POST", "/submit"),
            ("GET", "/version"),
            ("GET", "/resolve-image"),
            ("GET", "/secrets/tool-tree"),
            ("POST", "/secrets/push"),
            ("POST", "/secrets/commits"),
        ] {
            assert!(!allowed(method, path), "{method} {path}");
        }
    }

    #[test]
    fn the_server_imports_from_and_pushes_to_github_only() {
        for (path, call, key) in [
            ("/git/import", GitCall::Import, "source"),
            ("/git/push", GitCall::Push, "destination"),
        ] {
            let raw = format!("POST {path}?x HTTP/1.1\r\nContent-Length: 2\r\n\r\n");
            assert_eq!(admit_str(&raw).unwrap().git, Some(call));
            let over = MAX_GIT_BODY + 1;
            let raw = format!("POST {path} HTTP/1.1\r\nContent-Length: {over}\r\n\r\n");
            assert_eq!(admit_str(&raw).unwrap_err().status, 413);

            let check = |remote: &str| {
                call.check(format!(r#"{{"commit":"c","{key}":"{remote}"}}"#).as_bytes())
            };
            assert!(check("https://github.com/o/r.git").is_ok());
            for remote in [
                "http://169.254.169.254/latest/meta-data",
                "https://169.254.169.254/x",
                "https://localhost/x",
                "http://github.com/o/r",
                "https://github.com.example.com/o/r",
                "https://github.com:444/o/r",
                "https://github.com@example.com/o/r",
                "https://github.com",
                "",
            ] {
                assert_eq!(check(remote).unwrap_err().status, 403, "{path} {remote}");
            }
            let github = format!(r#""{key}":"https://github.com/o/r""#);
            for body in [
                String::new(),
                "[]".into(),
                r#"{"commit":"c"}"#.into(),
                // A repeated key could be read two ways.
                format!(r#"{{{github},"{key}":"https://x/y","commit":"c"}}"#),
                format!(r#"{{{github},"commit":"c"}} {{}}"#),
            ] {
                assert_eq!(
                    call.check(body.as_bytes()).unwrap_err().status,
                    400,
                    "{body}"
                );
            }
        }
        assert_eq!(admit_str("GET /usage HTTP/1.1\r\n\r\n").unwrap().git, None);
    }

    /// A head the filter and a lenient server could split differently.
    #[test]
    fn a_head_that_is_not_strictly_crlf_is_refused() {
        for raw in [
            // A bare LF inside a header value hides a second header.
            "POST /object/ HTTP/1.1\r\nX: a\nTransfer-Encoding: chunked\r\n\r\n",
            // A bare CR.
            "POST /object/ HTTP/1.1\r\nX: a\rTransfer-Encoding: chunked\r\n\r\n",
            // A NUL.
            "POST /object/ HTTP/1.1\r\nX: a\0b\r\n\r\n",
            // Whitespace before the colon.
            "POST /object/ HTTP/1.1\r\nTransfer-Encoding : chunked\r\n\r\n",
            // An empty name.
            "POST /object/ HTTP/1.1\r\n: x\r\n\r\n",
        ] {
            assert_eq!(admit_str(raw).unwrap_err().status, 400, "{raw:?}");
        }
    }

    #[test]
    fn a_body_over_the_cap_is_refused() {
        let raw = format!(
            "POST /object/ HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY + 1
        );
        assert_eq!(admit_str(&raw).unwrap_err().status, 413);
        let at_cap = format!("POST /object/ HTTP/1.1\r\nContent-Length: {MAX_BODY}\r\n\r\n");
        assert_eq!(admit_str(&at_cap).unwrap().content_length, MAX_BODY);
    }

    #[test]
    fn a_malformed_request_line_is_a_400() {
        for raw in [
            "GET /object/a\r\n\r\n",
            "GET /object/a HTTP/1.1 extra\r\n\r\n",
            "GET /object/a SPDY/3\r\n\r\n",
            " /object/a HTTP/1.1\r\n\r\n",
        ] {
            assert_eq!(admit_str(raw).unwrap_err().status, 400, "{raw:?}");
        }
    }
}
