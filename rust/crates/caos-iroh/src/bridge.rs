//! A loopback HTTP port that is really a ticket: [`LoopbackBridge`].
//!
//! Plenty of programs only know how to dial `http://host:port` -- git's own HTTP
//! helper, `curl`, a runner's `minreq`. A `caos://` ticket is none of those. The
//! bridge is the adapter: it listens on a loopback port and gives every TCP
//! connection made to it its own stream on ONE iroh connection to the ticket's
//! server, so the program on the near side sees an ordinary HTTP server.
//!
//! When that connection is gone (the server restarted, the machine slept), the
//! next request dials a new one. A request that was under way is lost.
//!
//! It is the one implementation of that adapter. `git-remote-caos` (git speaks
//! HTTP to it), `caos-iroh listen` (a long-lived port for anything else) and
//! `runnerd` (a macOS runner reaching a `caos://` server) all use this and not a
//! copy of it, so a fix to how the connection is dialled or retried lands in all
//! of them.
//!
//! # Bearer injection
//!
//! A bridge may be given a token. Every HTTP request that passes through then
//! carries `Authorization: Bearer <token>`, added by the bridge when the caller
//! sent no `Authorization` of its own. This is for a caller that cannot attach one
//! itself -- git's helper, say, where a header means a credential helper or
//! `http.extraHeader` -- and for keeping a runner's token out of a long-lived
//! process's environment. A caller's own `Authorization` always wins: the bridge
//! never overwrites what it was sent.
//!
//! Injection needs to see the request head, so a bridge with a token reads the
//! head of the FIRST request on each TCP connection, rewrites it, and splices the
//! rest. THE REWRITE FORCES `Connection: close`, so there is never a second
//! request on that connection to go out without the token: a keep-alive client
//! just opens a new connection, which is a new first request. (Before this, a
//! kept-alive second request went through unauthenticated and surfaced only as a
//! 401 from the server.) Without a token the bridge is a pure splice and never
//! looks at a byte.
//!
//! # Trust boundary
//!
//! **A bridge with a token gives that token's authority to every process on this
//! machine that can open `127.0.0.1:<port>`.** There is no peer authentication on
//! a loopback TCP port, and a local process that sends no `Authorization` simply
//! gets the bridge's. That is the price of keeping the token out of the runner's
//! own environment, and it is the right trade only on a host whose local
//! processes are already trusted with the runner (a dedicated runner Mac). The
//! token should be a runner's, and the ticket a runner ticket, which
//! `serve --runner-only` narrows to the runner endpoints: the worst a local
//! process can do is what the runner itself could. The port is loopback only and
//! the token file is read once and never logged.

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use iroh::endpoint::{RecvStream, SendStream};
use iroh::Endpoint;

use crate::{splice, Client, Ticket};

/// The longest request head the bridge will buffer while looking for the end of
/// the headers. A real one is well under a kilobyte; the bound is what stops a
/// peer that never finishes its head from growing it for ever.
const MAX_HEAD: usize = 64 * 1024;

/// A listening loopback port forwarding every connection to a ticket.
///
/// Dropping it stops accepting: the accept loop is aborted. Streams already
/// spliced run to their own end.
pub struct LoopbackBridge {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl LoopbackBridge {
    /// Bind `127.0.0.1:<port>` (`0` for any free port) and start forwarding.
    ///
    /// Must be called inside a tokio runtime, which keeps running the accept loop
    /// for as long as it lives. The iroh connection is dialled by the first
    /// request, not here: binding then cannot fail because a relay is down, and a
    /// bad ticket is reported by the first request failing with the reason on
    /// stderr, which is where the caller is already looking.
    pub async fn bind(ticket: Ticket, port: u16, bearer: Option<String>) -> Result<Self, String> {
        Self::bind_with(Link::new(None, Dial::Ticket(ticket)), port, bearer).await
    }

    /// Like [`bind`](Self::bind), but over a client the caller has already
    /// connected -- for a caller (a test) that dials on an endpoint of its own
    /// rather than the one `Client::connect` builds.
    pub async fn bind_on(
        client: Client,
        port: u16,
        bearer: Option<String>,
    ) -> Result<Self, String> {
        Self::bind_with(Link::new(Some(client), Dial::Never), port, bearer).await
    }

    /// Like [`bind`](Self::bind), but dialling, and dialling again, on an endpoint
    /// the caller made.
    pub async fn bind_dialling(
        endpoint: Endpoint,
        ticket: Ticket,
        port: u16,
        bearer: Option<String>,
    ) -> Result<Self, String> {
        Self::bind_with(
            Link::new(None, Dial::Endpoint(endpoint, ticket)),
            port,
            bearer,
        )
        .await
    }

    /// Like [`bind`](Self::bind), but on a caller-chosen address (`:0` for any
    /// free port). The caller is responsible for it being loopback.
    pub async fn bind_addr(
        ticket: Ticket,
        addr: SocketAddr,
        bearer: Option<String>,
    ) -> Result<Self, String> {
        Self::bind_with_addr(Link::new(None, Dial::Ticket(ticket)), addr, bearer).await
    }

    async fn bind_with(link: Link, port: u16, bearer: Option<String>) -> Result<Self, String> {
        let addr = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
        Self::bind_with_addr(link, addr, bearer).await
    }

    async fn bind_with_addr(
        link: Link,
        addr: SocketAddr,
        bearer: Option<String>,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| format!("listening on loopback: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("reading the loopback port: {e}"))?;
        let task = tokio::spawn(forward(listener, link, bearer));
        Ok(Self { addr, task })
    }

    /// The address the bridge listens on.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The port the bridge listens on.
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// `http://127.0.0.1:<port>`, what a caller sets as its server URL. No
    /// trailing slash: callers join paths onto it.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for LoopbackBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The bridge's connection, and how to replace it.
struct Link {
    /// Held while dialling, so requests that arrive together share one dial.
    client: Mutex<Option<Arc<Client>>>,
    dial: Dial,
}

/// What to do when a request finds no live connection.
enum Dial {
    /// Dial this ticket.
    Ticket(Ticket),
    /// The same, on this endpoint.
    Endpoint(Endpoint, Ticket),
    /// Nothing: the caller handed over a connection and no ticket.
    Never,
}

impl Link {
    fn new(client: Option<Client>, dial: Dial) -> Self {
        Self {
            client: Mutex::new(client.map(Arc::new)),
            dial,
        }
    }

    /// A stream on the live connection, dialling when there is none. Dialling
    /// again is safe: no byte of the caller's request has been sent yet.
    ///
    /// The client is returned too, because dropping the last handle closes the
    /// connection under a stream that is still running.
    async fn open(&self) -> Result<(Arc<Client>, SendStream, RecvStream), String> {
        // The lock is not held while opening: that waits when the connection has
        // as many streams as the server allows.
        let seen = self.client.lock().await.clone();
        let mut lost = None;
        if let Some(client) = &seen {
            match client.open().await {
                Ok((send, recv)) => return Ok((client.clone(), send, recv)),
                Err(error) => lost = Some(error),
            }
        }
        let client = self.redial(seen, lost).await?;
        let (send, recv) = client.open().await?;
        Ok((client, send, recv))
    }

    /// The connection that replaces `seen`, dialled here unless another request
    /// has replaced it already.
    async fn redial(
        &self,
        seen: Option<Arc<Client>>,
        lost: Option<String>,
    ) -> Result<Arc<Client>, String> {
        let mut held = self.client.lock().await;
        if let Some(client) = held.as_ref() {
            if !seen.is_some_and(|seen| Arc::ptr_eq(&seen, client)) {
                return Ok(client.clone());
            }
        }
        let client = match &self.dial {
            Dial::Ticket(ticket) => Client::connect(ticket).await?,
            Dial::Endpoint(endpoint, ticket) => {
                Client::connect_on(endpoint.clone(), ticket).await?
            }
            Dial::Never => {
                return Err(lost.unwrap_or_else(|| "the bridge has no connection".to_string()))
            }
        };
        if let Some(error) = lost {
            eprintln!("caos-iroh: bridge: connected again after: {error}");
        }
        let client = Arc::new(client);
        *held = Some(client.clone());
        Ok(client)
    }
}

/// Accept connections and give each its own stream.
async fn forward(listener: TcpListener, link: Link, bearer: Option<String>) {
    let link = Arc::new(link);
    let bearer = Arc::new(bearer);
    loop {
        let (socket, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                eprintln!("caos-iroh: bridge accepting: {error}");
                return;
            }
        };
        let (link, bearer) = (link.clone(), bearer.clone());
        tokio::spawn(async move {
            if let Err(error) = carry(socket, &link, bearer.as_deref()).await {
                eprintln!("caos-iroh: bridge: {error}");
            }
        });
    }
}

/// Carry one TCP connection over one stream.
async fn carry(mut socket: TcpStream, link: &Link, bearer: Option<&str>) -> Result<(), String> {
    // READ AND REWRITE THE HEAD BEFORE DIALLING when there is a token, so a
    // connection that never sends one costs nothing and a malformed one is
    // refused here rather than forwarded.
    let head = match bearer {
        Some(token) => Some(read_head_and_inject(&mut socket, token).await?),
        None => None,
    };
    // ONE connection for every request that finds it alive; each is a stream on it.
    let (_client, mut send, recv) = link.open().await?;
    if let Some(head) = head {
        send.write_all(&head)
            .await
            .map_err(|e| format!("writing the request head: {e}"))?;
    }
    let (read, write) = socket.into_split();
    splice(send, recv, read, write).await
}

/// Read up to and including the blank line that ends a request head, and return
/// it with `Authorization: Bearer <token>` added unless it already has one.
///
/// Anything read past the blank line (the start of a body) is returned with it, in
/// order, so the caller can write the whole `Vec` and then splice the rest.
async fn read_head_and_inject(socket: &mut TcpStream, token: &str) -> Result<Vec<u8>, String> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    // One deadline for the whole head, so a local peer that dribbles bytes cannot
    // hold a task open for ever.
    let deadline = tokio::time::Instant::now() + crate::filter::HEAD_TIMEOUT;
    loop {
        if find_head_end(&raw).is_some() {
            break;
        }
        if raw.len() > MAX_HEAD {
            return Err(format!("a request head over {MAX_HEAD} bytes"));
        }
        let read = tokio::time::timeout_at(deadline, socket.read(&mut buf))
            .await
            .map_err(|_| "the request head did not arrive in time".to_string())?
            .map_err(|e| format!("reading the request head: {e}"))?;
        if read == 0 {
            return Err("the connection ended inside a request head".to_string());
        }
        raw.extend_from_slice(&buf[..read]);
    }
    inject_bearer(&raw, token)
}

/// Offset just past the blank line ending the head, if the head is complete.
pub(crate) fn find_head_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| at + 4)
}

/// Add `Authorization: Bearer <token>` to a buffer that begins with a complete
/// request head, unless the head already carries an `Authorization` header.
///
/// A token with a CR or LF in it is refused: it would end the header early and
/// let the rest of the token be read as headers of its own.
///
/// The head is also rewritten to `Connection: close`: injection sees only the
/// FIRST request on a TCP connection, so a keep-alive client's second request
/// would otherwise go out with no token and fail as a 401 a long way from here.
/// Closing after each response makes every request a first request. A caller's
/// own `Connection` and `Keep-Alive` headers are replaced, not kept.
///
/// A head that is not strictly CRLF-framed (a bare `\n` or `\r`, a NUL) is
/// refused: this parser and the server's could otherwise disagree about which
/// header is which, and `Authorization` is the one that matters.
pub(crate) fn inject_bearer(raw: &[u8], token: &str) -> Result<Vec<u8>, String> {
    if token.contains(['\r', '\n']) {
        return Err("a bearer token may not contain a line break".to_string());
    }
    let end = find_head_end(raw).ok_or("the request head is not complete")?;
    let head = &raw[..end];
    let text = std::str::from_utf8(head).map_err(|_| "the request head is not UTF-8")?;
    for (at, &byte) in head.iter().enumerate() {
        let bad = match byte {
            0 => true,
            b'\r' => head.get(at + 1) != Some(&b'\n'),
            b'\n' => at == 0 || head[at - 1] != b'\r',
            _ => false,
        };
        if bad {
            return Err("the request head has a bare CR, bare LF or NUL".to_string());
        }
    }
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut already = false;
    let mut out = Vec::with_capacity(raw.len() + token.len() + 48);
    out.extend_from_slice(request_line.as_bytes());
    out.extend_from_slice(b"\r\n");
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let name = line.split_once(':').map(|(name, _)| name.trim());
        match name {
            Some(name) if name.eq_ignore_ascii_case("connection") => continue,
            Some(name) if name.eq_ignore_ascii_case("keep-alive") => continue,
            Some(name) if name.eq_ignore_ascii_case("authorization") => already = true,
            _ => {}
        }
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if !already {
        out.extend_from_slice(format!("Authorization: Bearer {token}\r\n").as_bytes());
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    // Whatever followed the blank line (the start of a body) is carried through.
    out.extend_from_slice(&raw[end..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bearer_goes_after_the_last_header_and_before_the_body() {
        let raw = b"POST /runner/poll HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}";
        let out = inject_bearer(raw, "tok").unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "POST /runner/poll HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\
             Authorization: Bearer tok\r\nConnection: close\r\n\r\n{}"
        );
    }

    #[test]
    fn a_callers_own_authorization_is_never_overwritten() {
        let raw = b"GET / HTTP/1.1\r\nauthorization: Bearer theirs\r\n\r\n";
        let out = String::from_utf8(inject_bearer(raw, "mine").unwrap()).unwrap();
        assert_eq!(
            out,
            "GET / HTTP/1.1\r\nauthorization: Bearer theirs\r\nConnection: close\r\n\r\n"
        );
        assert!(!out.contains("mine"));
    }

    /// A keep-alive client is turned into a close one, so its second request is a
    /// new connection and a new first request, and gets the token too.
    #[test]
    fn keep_alive_is_replaced_by_close() {
        let raw = b"GET / HTTP/1.1\r\nHost: x\r\nConnection: keep-alive\r\n\
                    Keep-Alive: timeout=5\r\n\r\n";
        let out = String::from_utf8(inject_bearer(raw, "t").unwrap()).unwrap();
        assert_eq!(
            out,
            "GET / HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer t\r\nConnection: close\r\n\r\n"
        );
    }

    #[test]
    fn a_head_that_is_not_strictly_crlf_is_refused() {
        for raw in [
            &b"GET / HTTP/1.1\r\nX: a\nAuthorization: x\r\n\r\n"[..],
            b"GET / HTTP/1.1\r\nX: a\rb\r\n\r\n",
            b"GET / HTTP/1.1\r\nX: a\0b\r\n\r\n",
        ] {
            assert!(inject_bearer(raw, "t").is_err(), "{raw:?}");
        }
    }

    #[test]
    fn a_header_that_merely_mentions_authorization_does_not_count() {
        let raw = b"GET / HTTP/1.1\r\nX-Note: authorization: Bearer x\r\n\r\n";
        // (`X-Note`'s value merely contains the words: the header is not one.)
        let out = String::from_utf8(inject_bearer(raw, "mine").unwrap()).unwrap();
        assert!(out.contains("Authorization: Bearer mine\r\n"), "{out}");
    }

    #[test]
    fn a_token_with_a_line_break_is_refused() {
        let raw = b"GET / HTTP/1.1\r\n\r\n";
        assert!(inject_bearer(raw, "a\r\nX-Evil: 1").is_err());
        assert!(inject_bearer(raw, "a\nb").is_err());
    }

    #[test]
    fn an_incomplete_head_is_an_error_not_a_guess() {
        assert!(inject_bearer(b"GET / HTTP/1.1\r\nHost: x\r\n", "t").is_err());
        assert_eq!(find_head_end(b"GET / HTTP/1.1\r\nHost: x\r\n"), None);
        assert_eq!(find_head_end(b"GET / HTTP/1.1\r\n\r\nbody"), Some(18));
    }
}
