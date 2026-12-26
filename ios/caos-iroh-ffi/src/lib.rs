//! C FFI over iroh for the CAOS iOS app.
//!
//! Swift cannot link iroh directly, so this crate exposes the smallest C surface
//! the app needs to talk to a `caos://` server:
//!
//! * [`CaosIrohClient`] — one iroh connection to a ticket's server, plus the
//!   tokio runtime that drives it. Create once, share across threads.
//! * [`caos_iroh_request`] — one blocking HTTP/1.1 exchange on its own stream.
//! * [`CaosIrohCancelToken`] — PER REQUEST, and the reason this exists as a
//!   separate object. A Swift `Task` that is cancelled must abort exactly the
//!   request it started and nothing else: cancelling the whole client would tear
//!   down the other streams multiplexed on the connection (a long `GET /run`
//!   beside a status poll), and a client-wide flag cannot tell them apart. The
//!   caller makes a token, hands it to one request, and may cancel it from any
//!   thread at any time, before, during or after the call.
//!
//! The wire protocol is the same as `rust/crates/caos-iroh` (dumbpipe's
//! `DUMBPIPEV0` ALPN + `hello`, then raw HTTP/1.1 on the stream). It is
//! re-implemented here instead of depended on because that crate is a member of
//! the Linux workspace (iroh 1.2, `process`/`io-std` tokio features, unix-only
//! helpers) and this one is built for iOS with its own lock.
//!
//! # Ownership and threading rules (the header repeats them)
//!
//! * Every `*_new`/`*_connect` has exactly one matching `*_free`.
//! * A client may be freed while no request is in flight on it. Requests hold no
//!   reference to the client after they return.
//! * A cancel token may be cancelled and freed from any thread; freeing it does
//!   not cancel. A token is single-use: after it has been cancelled, requests
//!   started with it fail immediately with `CAOS_IROH_CANCELLED`.
//! * No function unwinds across the FFI boundary: every entry point catches
//!   panics and reports `CAOS_IROH_PANIC`. (The release profile also aborts on
//!   panic; the catch makes the test and debug builds behave.)

use std::ffi::{c_char, c_int, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh::endpoint::{presets, Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr};
use iroh_tickets::endpoint::EndpointTicket;
use tokio::io::AsyncReadExt;
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

/// dumbpipe's ALPN, so a ticket from `caos-iroh serve` (or stock `dumbpipe`)
/// is the whole credential.
pub const ALPN: &[u8] = b"DUMBPIPEV0";
/// The five bytes dumbpipe's opener writes first; a stream is invisible to the
/// peer until it carries data.
pub const HELLO: &[u8; 5] = b"hello";
const URL_SCHEME: &str = "caos://";

/// Status codes returned by every fallible entry point. `0` is success; HTTP
/// statuses are reported in the response, not here.
pub const CAOS_IROH_OK: c_int = 0;
pub const CAOS_IROH_BAD_ARGUMENT: c_int = 1;
pub const CAOS_IROH_BAD_TICKET: c_int = 2;
pub const CAOS_IROH_CONNECT_FAILED: c_int = 3;
pub const CAOS_IROH_REQUEST_FAILED: c_int = 4;
pub const CAOS_IROH_CANCELLED: c_int = 5;
pub const CAOS_IROH_TIMEOUT: c_int = 6;
pub const CAOS_IROH_PANIC: c_int = 7;

// ---------------------------------------------------------------------------
// Cancel token
// ---------------------------------------------------------------------------

/// One request's cancellation handle. Opaque to C.
pub struct CaosIrohCancelToken {
    token: CancellationToken,
}

/// Make a token. Never null.
#[no_mangle]
pub extern "C" fn caos_iroh_cancel_token_new() -> *mut CaosIrohCancelToken {
    Box::into_raw(Box::new(CaosIrohCancelToken {
        token: CancellationToken::new(),
    }))
}

/// Cancel whatever request holds this token (or will). Idempotent; safe from any
/// thread; a null pointer is ignored.
///
/// # Safety
/// `token` must be null or a live pointer from [`caos_iroh_cancel_token_new`].
#[no_mangle]
pub unsafe extern "C" fn caos_iroh_cancel_token_cancel(token: *const CaosIrohCancelToken) {
    if let Some(token) = token.as_ref() {
        token.token.cancel();
    }
}

/// Free a token. Does NOT cancel. A null pointer is ignored.
///
/// # Safety
/// `token` must be null or a pointer from [`caos_iroh_cancel_token_new`] not
/// freed before, and no request may still be using it.
#[no_mangle]
pub unsafe extern "C" fn caos_iroh_cancel_token_free(token: *mut CaosIrohCancelToken) {
    if !token.is_null() {
        drop(Box::from_raw(token));
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// A connection to one caos server. Opaque to C.
pub struct CaosIrohClient {
    runtime: Runtime,
    /// Kept so the connection stays alive: dropping the endpoint closes it.
    endpoint: Endpoint,
    /// The live connection, replaced when a stream cannot be opened on it (the
    /// server restarted, the app was suspended). `Arc` so replacing it cannot cut
    /// off an exchange that is still using the old one.
    connection: Mutex<Arc<Connection>>,
    addr: EndpointAddr,
}

fn parse_ticket(url: &str) -> Result<EndpointAddr, String> {
    let body = url
        .strip_prefix(URL_SCHEME)
        .ok_or_else(|| format!("not a caos URL (expected {URL_SCHEME}<ticket>)"))?;
    // Tickets minted when a token was part of the protocol carry `.<hex>`; an
    // iroh ticket is base32 and has no dot, so the suffix is safe to ignore.
    let ticket = body.split_once('.').map_or(body, |(ticket, _)| ticket);
    let ticket: EndpointTicket = ticket
        .parse()
        .map_err(|e| format!("invalid endpoint ticket: {e}"))?;
    Ok(ticket.endpoint_addr().clone())
}

/// The client's endpoint builder. Mirrors `caos_iroh::client_endpoint_builder`:
/// the OS trust store, no n0 relays or DNS, and the TICKET's relay as this
/// client's own relay map.
fn endpoint_builder(addr: &EndpointAddr) -> iroh::endpoint::Builder {
    let builder =
        Endpoint::builder(presets::Minimal).ca_tls_config(iroh_relay::tls::CaTlsConfig::system());
    let relays: Vec<String> = addr.relay_urls().map(|url| url.to_string()).collect();
    if relays.is_empty() {
        return builder.relay_mode(iroh::RelayMode::Disabled);
    }
    match iroh_relay::RelayMap::try_from_iter(relays.iter().map(String::as_str)) {
        Ok(map) => builder.relay_mode(iroh::RelayMode::Custom(map)),
        Err(_) => builder.relay_mode(iroh::RelayMode::Disabled),
    }
}

fn new_runtime() -> Result<Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("starting a runtime: {e}"))
}

impl CaosIrohClient {
    fn connect(
        url: &str,
        cancel: &CancellationToken,
        timeout: Duration,
    ) -> Result<Self, (c_int, String)> {
        let addr = parse_ticket(url).map_err(|e| (CAOS_IROH_BAD_TICKET, e))?;
        let runtime = new_runtime().map_err(|e| (CAOS_IROH_CONNECT_FAILED, e))?;
        let dial = async {
            let endpoint = endpoint_builder(&addr).bind().await.map_err(|e| {
                (
                    CAOS_IROH_CONNECT_FAILED,
                    format!("binding an endpoint: {e}"),
                )
            })?;
            let connection = endpoint.connect(addr.clone(), ALPN).await.map_err(|e| {
                (
                    CAOS_IROH_CONNECT_FAILED,
                    format!("connecting to {}: {e}", addr.id.fmt_short()),
                )
            })?;
            Ok::<_, (c_int, String)>((endpoint, connection))
        };
        let (endpoint, connection) = runtime.block_on(async {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err((CAOS_IROH_CANCELLED, "cancelled".to_string())),
                r = tokio::time::timeout(timeout, dial) => match r {
                    Ok(r) => r,
                    Err(_) => Err((CAOS_IROH_TIMEOUT, "connecting: timed out".to_string())),
                },
            }
        })?;
        Ok(Self {
            runtime,
            endpoint,
            connection: Mutex::new(Arc::new(connection)),
            addr,
        })
    }

    fn current(&self) -> Arc<Connection> {
        self.connection.lock().expect("connection lock").clone()
    }

    /// Open a stream, redialling once if the cached connection is dead. Safe to
    /// retry blind: no request byte has been written yet.
    async fn open(&self) -> Result<(SendStream, RecvStream), String> {
        if let Ok(pair) = self.try_open(&self.current()).await {
            return Ok(pair);
        }
        let connection = self
            .endpoint
            .connect(self.addr.clone(), ALPN)
            .await
            .map_err(|e| format!("reconnecting to {}: {e}", self.addr.id.fmt_short()))?;
        let connection = Arc::new(connection);
        *self.connection.lock().expect("connection lock") = connection.clone();
        self.try_open(&connection).await
    }

    async fn try_open(&self, connection: &Connection) -> Result<(SendStream, RecvStream), String> {
        let (mut send, recv) = connection
            .open_bi()
            .await
            .map_err(|e| format!("opening a stream: {e}"))?;
        send.write_all(HELLO)
            .await
            .map_err(|e| format!("writing the handshake: {e}"))?;
        Ok((send, recv))
    }
}

// ---------------------------------------------------------------------------
// Responses and errors
// ---------------------------------------------------------------------------

/// One HTTP response, owned by Rust. Free with [`caos_iroh_response_free`].
///
/// `body`/`body_len` and `reason` stay valid until then. Headers are not
/// surfaced: the app reads status and body, which is all the caos API uses.
#[repr(C)]
pub struct CaosIrohResponse {
    pub status: u16,
    pub reason: *mut c_char,
    pub body: *mut u8,
    pub body_len: usize,
}

fn cstring(text: &str) -> *mut c_char {
    // Interior NULs cannot appear in a C string; replace rather than lose the message.
    CString::new(text.replace('\0', "?"))
        .map(CString::into_raw)
        .unwrap_or(ptr::null_mut())
}

/// Write `message` to `*error_out` if the caller supplied one.
///
/// # Safety
/// `error_out` must be null or valid for a pointer write.
unsafe fn set_error(error_out: *mut *mut c_char, message: &str) {
    if !error_out.is_null() {
        *error_out = cstring(message);
    }
}

/// Free a string this library returned (an error message). Null is ignored.
///
/// # Safety
/// `string` must be null or a pointer this library returned, not freed before.
#[no_mangle]
pub unsafe extern "C" fn caos_iroh_string_free(string: *mut c_char) {
    if !string.is_null() {
        drop(CString::from_raw(string));
    }
}

/// Free a response and everything it owns. Null is ignored.
///
/// # Safety
/// `response` must be null or a pointer from [`caos_iroh_request`], not freed before.
#[no_mangle]
pub unsafe extern "C" fn caos_iroh_response_free(response: *mut CaosIrohResponse) {
    if response.is_null() {
        return;
    }
    let response = Box::from_raw(response);
    caos_iroh_string_free(response.reason);
    if !response.body.is_null() {
        drop(Vec::from_raw_parts(
            response.body,
            response.body_len,
            response.body_len,
        ));
    }
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

/// Connect to a `caos://<ticket>` server. Blocks until connected, cancelled, or
/// `timeout_ms` passes (`0` means no limit). Returns null on failure, with a
/// status in `*status_out` and a message in `*error_out` (free it with
/// [`caos_iroh_string_free`]); either out pointer may be null.
///
/// `cancel` may be null.
///
/// # Safety
/// `url` must be a valid NUL-terminated string; out pointers null or writable;
/// `cancel` null or live.
#[no_mangle]
pub unsafe extern "C" fn caos_iroh_client_connect(
    url: *const c_char,
    timeout_ms: u64,
    cancel: *const CaosIrohCancelToken,
    status_out: *mut c_int,
    error_out: *mut *mut c_char,
) -> *mut CaosIrohClient {
    let result = catch_unwind(AssertUnwindSafe(|| {
        if url.is_null() {
            return Err((CAOS_IROH_BAD_ARGUMENT, "url is null".to_string()));
        }
        let url = CStr::from_ptr(url)
            .to_str()
            .map_err(|_| (CAOS_IROH_BAD_ARGUMENT, "url is not UTF-8".to_string()))?;
        let cancel = cancel_of(cancel);
        CaosIrohClient::connect(url, &cancel, limit(timeout_ms))
    }));
    match result {
        Ok(Ok(client)) => {
            if !status_out.is_null() {
                *status_out = CAOS_IROH_OK;
            }
            Box::into_raw(Box::new(client))
        }
        Ok(Err((code, message))) => {
            if !status_out.is_null() {
                *status_out = code;
            }
            set_error(error_out, &message);
            ptr::null_mut()
        }
        Err(_) => {
            if !status_out.is_null() {
                *status_out = CAOS_IROH_PANIC;
            }
            set_error(error_out, "internal panic");
            ptr::null_mut()
        }
    }
}

/// Free a client, closing its connection. Null is ignored.
///
/// # Safety
/// `client` must be null or from [`caos_iroh_client_connect`], not freed before,
/// with no request in flight on it.
#[no_mangle]
pub unsafe extern "C" fn caos_iroh_client_free(client: *mut CaosIrohClient) {
    if client.is_null() {
        return;
    }
    let client = Box::from_raw(client);
    // `Endpoint::close` is async and may wait; bound it so freeing never hangs
    // the caller (usually a deinit on the main thread).
    let _ = catch_unwind(AssertUnwindSafe(|| {
        client.runtime.block_on(async {
            let _ = tokio::time::timeout(Duration::from_millis(100), client.endpoint.close()).await;
        });
    }));
    // Dropping the runtime from inside no runtime context is fine; it joins its workers.
    drop(client);
}

/// One HTTP/1.1 request on its own stream; blocks for the whole response.
///
/// * `method`, `path`: NUL-terminated (`"GET"`, `"/run?..."`).
/// * `header_names`/`header_values`: `header_count` parallel NUL-terminated
///   strings; may be null when the count is 0.
/// * `body`/`body_len`: optional request body; `body` may be null when the length is 0.
/// * `timeout_ms`: bounds the whole exchange; `0` means no limit.
/// * `cancel`: optional per-request token. Cancelling it makes this call return
///   `CAOS_IROH_CANCELLED` promptly and drops only THIS stream.
///
/// Returns `CAOS_IROH_OK` and sets `*response_out` on any HTTP response (even a
/// 404); otherwise a status code and, if `error_out` is non-null, a message.
///
/// # Safety
/// All pointers must be valid for their stated lengths; `client` must be live.
#[no_mangle]
pub unsafe extern "C" fn caos_iroh_request(
    client: *const CaosIrohClient,
    method: *const c_char,
    path: *const c_char,
    header_names: *const *const c_char,
    header_values: *const *const c_char,
    header_count: usize,
    body: *const u8,
    body_len: usize,
    timeout_ms: u64,
    cancel: *const CaosIrohCancelToken,
    response_out: *mut *mut CaosIrohResponse,
    error_out: *mut *mut c_char,
) -> c_int {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let client = client
            .as_ref()
            .ok_or((CAOS_IROH_BAD_ARGUMENT, "client is null".to_string()))?;
        if response_out.is_null() {
            return Err((CAOS_IROH_BAD_ARGUMENT, "response_out is null".to_string()));
        }
        let method = c_str(method, "method")?;
        let path = c_str(path, "path")?;
        let mut headers = Vec::with_capacity(header_count);
        for i in 0..header_count {
            if header_names.is_null() || header_values.is_null() {
                return Err((CAOS_IROH_BAD_ARGUMENT, "header arrays are null".to_string()));
            }
            headers.push((
                c_str(*header_names.add(i), "header name")?,
                c_str(*header_values.add(i), "header value")?,
            ));
        }
        let body = if body_len == 0 {
            None
        } else if body.is_null() {
            return Err((CAOS_IROH_BAD_ARGUMENT, "body is null".to_string()));
        } else {
            Some(std::slice::from_raw_parts(body, body_len))
        };
        let cancel = cancel_of(cancel);
        let response = run_request(
            client,
            method,
            path,
            &headers,
            body,
            limit(timeout_ms),
            &cancel,
        )?;
        Ok(response)
    }));
    match outcome {
        Ok(Ok(response)) => {
            let mut body = response.body.into_boxed_slice();
            let response = Box::new(CaosIrohResponse {
                status: response.status,
                reason: cstring(&response.reason),
                body_len: body.len(),
                body: body.as_mut_ptr(),
            });
            // Ownership of the buffer moves to the response; `response_free`
            // rebuilds the Vec with len == capacity.
            std::mem::forget(body);
            *response_out = Box::into_raw(response);
            CAOS_IROH_OK
        }
        Ok(Err((code, message))) => {
            set_error(error_out, &message);
            code
        }
        Err(_) => {
            set_error(error_out, "internal panic");
            CAOS_IROH_PANIC
        }
    }
}

unsafe fn c_str<'a>(text: *const c_char, what: &str) -> Result<&'a str, (c_int, String)> {
    if text.is_null() {
        return Err((CAOS_IROH_BAD_ARGUMENT, format!("{what} is null")));
    }
    CStr::from_ptr(text)
        .to_str()
        .map_err(|_| (CAOS_IROH_BAD_ARGUMENT, format!("{what} is not UTF-8")))
}

/// A null token is a token nobody will cancel. A real one is cloned, so the
/// caller's `free` cannot dangle under a request.
unsafe fn cancel_of(token: *const CaosIrohCancelToken) -> CancellationToken {
    token.as_ref().map(|t| t.token.clone()).unwrap_or_default()
}

fn limit(timeout_ms: u64) -> Duration {
    if timeout_ms == 0 {
        // "No limit" in practice: a century is not a limit anyone reaches.
        Duration::from_secs(60 * 60 * 24 * 365 * 100)
    } else {
        Duration::from_millis(timeout_ms)
    }
}

// ---------------------------------------------------------------------------
// The exchange
// ---------------------------------------------------------------------------

struct Response {
    status: u16,
    reason: String,
    body: Vec<u8>,
}

fn run_request(
    client: &CaosIrohClient,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Response, (c_int, String)> {
    if cancel.is_cancelled() {
        return Err((CAOS_IROH_CANCELLED, "cancelled".to_string()));
    }
    let request = encode_request(method, path, headers, body);
    client.runtime.block_on(async {
        let exchange = async {
            let (send, recv) = client
                .open()
                .await
                .map_err(|e| (CAOS_IROH_REQUEST_FAILED, e))?;
            exchange(send, recv, method, request)
                .await
                .map_err(|e| (CAOS_IROH_REQUEST_FAILED, e))
        };
        tokio::select! {
            biased;
            // Dropping `exchange` drops this request's stream halves, which
            // resets the stream and leaves every other stream on the
            // connection alone.
            _ = cancel.cancelled() => Err((CAOS_IROH_CANCELLED, "cancelled".to_string())),
            r = tokio::time::timeout(timeout, exchange) => match r {
                Ok(r) => r,
                Err(_) => Err((CAOS_IROH_TIMEOUT, format!("{method} {path}: timed out"))),
            },
        }
    })
}

/// Serialize a request. `Connection: close` because the stream IS the
/// connection: one request, one stream. `Host` is a placeholder HTTP/1.1 needs.
pub fn encode_request(
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Vec<u8> {
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: caos\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    let mut bytes = request.into_bytes();
    if let Some(body) = body {
        bytes.extend_from_slice(body);
    }
    bytes
}

async fn exchange(
    mut send: SendStream,
    mut recv: RecvStream,
    method: &str,
    request: Vec<u8>,
) -> Result<Response, String> {
    send.write_all(&request)
        .await
        .map_err(|e| format!("writing the request: {e}"))?;
    send.finish().map_err(|e| format!("finishing: {e}"))?;
    read_response(&mut recv, method).await
}

/// Read one response, framed by its own headers (chunked terminator,
/// `Content-Length`, or end of stream). Reading to EOF alone hangs on streamed
/// bodies: the server leaves the stream open after the last chunk.
async fn read_response(recv: &mut RecvStream, method: &str) -> Result<Response, String> {
    let mut raw = Vec::new();
    let (head_end, body_start) = loop {
        if let Some(split) = find_header_end(&raw) {
            break split;
        }
        if !read_more(recv, &mut raw).await? {
            return Err(format!(
                "the response ended inside its headers after {} bytes",
                raw.len()
            ));
        }
    };
    let head = decode_head(&raw[..head_end])?;
    let mut body = raw[body_start..].to_vec();
    // A HEAD response, and the bodiless statuses, carry no body whatever their
    // headers claim.
    let body = if method.eq_ignore_ascii_case("HEAD")
        || head.status == 204
        || head.status == 304
        || (100..200).contains(&head.status)
    {
        Vec::new()
    } else if head.chunked {
        loop {
            if let Some(decoded) = dechunk(&body)? {
                break decoded;
            }
            if !read_more(recv, &mut body).await? {
                return Err("the response ended inside a chunked body".to_string());
            }
        }
    } else if let Some(length) = head.content_length {
        while body.len() < length {
            if !read_more(recv, &mut body).await? {
                return Err(format!(
                    "the response ended after {} of {length} body bytes",
                    body.len()
                ));
            }
        }
        body.truncate(length);
        body
    } else {
        while read_more(recv, &mut body).await? {}
        body
    };
    Ok(Response {
        status: head.status,
        reason: head.reason,
        body,
    })
}

async fn read_more(recv: &mut RecvStream, into: &mut Vec<u8>) -> Result<bool, String> {
    let mut buf = [0u8; 64 * 1024];
    // The TOKIO `read`, spelled out: the stream carries an inherent one with a
    // different signature.
    let read = AsyncReadExt::read(recv, &mut buf)
        .await
        .map_err(|e| format!("reading the response: {e}"))?;
    into.extend_from_slice(&buf[..read]);
    Ok(read > 0)
}

struct Head {
    status: u16,
    reason: String,
    chunked: bool,
    content_length: Option<usize>,
}

fn decode_head(head: &[u8]) -> Result<Head, String> {
    let head = std::str::from_utf8(head).map_err(|_| "the response head is not UTF-8")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut fields = status_line.splitn(3, ' ');
    let version = fields.next().unwrap_or_default();
    if !version.starts_with("HTTP/") {
        return Err(format!("not an HTTP response: {status_line:?}"));
    }
    let status: u16 = fields
        .next()
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| format!("no status code in {status_line:?}"))?;
    let reason = fields.next().unwrap_or("").to_string();
    let mut chunked = false;
    let mut content_length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let (name, value) = (name.trim(), value.trim());
        if name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse().ok();
        }
    }
    Ok(Head {
        status,
        reason,
        chunked,
        // Chunked wins, as HTTP requires.
        content_length: if chunked { None } else { content_length },
    })
}

fn find_header_end(raw: &[u8]) -> Option<(usize, usize)> {
    raw.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| (at, at + 4))
        .or_else(|| {
            raw.windows(2)
                .position(|w| w == b"\n\n")
                .map(|at| (at, at + 2))
        })
}

/// Undo `Transfer-Encoding: chunked`. `Ok(None)` means "incomplete, read more";
/// `Err` is framing that can never become valid.
fn dechunk(mut body: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut out = Vec::with_capacity(body.len());
    loop {
        let Some(line_end) = body.windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let header = std::str::from_utf8(&body[..line_end])
            .map_err(|_| "a chunk header that is not UTF-8".to_string())?;
        let size = header.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size, 16)
            .map_err(|_| format!("a chunk size that is not hex: {size:?}"))?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(Some(out));
        }
        if body.len() < size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

/// The version of this library, for the app's diagnostics. Static; do not free.
#[no_mangle]
pub extern "C" fn caos_iroh_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;
    use std::ffi::CString;

    #[test]
    fn a_request_carries_its_body_and_length() {
        let encoded = encode_request("POST", "/object/", &[("x-caos", "1")], Some(b"blob 3\0abc"));
        let text = String::from_utf8_lossy(&encoded);
        assert!(text.starts_with("POST /object/ HTTP/1.1\r\n"), "{text}");
        assert!(text.contains("x-caos: 1\r\n"), "{text}");
        assert!(text.contains("Content-Length: 10\r\n"), "{text}");
        assert!(text.ends_with("\r\n\r\nblob 3\0abc"), "{text}");
    }

    #[test]
    fn chunked_framing_beats_a_content_length_beside_it() {
        let head =
            decode_head(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 5")
                .unwrap();
        assert!(head.chunked);
        assert_eq!(head.content_length, None);
    }

    #[test]
    fn a_chunked_body_is_reassembled_and_a_short_one_asks_for_more() {
        let body = b"5\r\nhello\r\n1;ext=1\r\n \r\n5\r\nworld\r\n0\r\n\r\n";
        assert_eq!(dechunk(body).unwrap(), Some(b"hello world".to_vec()));
        assert_eq!(dechunk(b"5\r\nhel").unwrap(), None);
        assert!(dechunk(b"zz\r\nhello\r\n").is_err());
    }

    #[test]
    fn a_ticket_url_round_trips_and_ignores_a_legacy_token() {
        let key = SecretKey::from_bytes(&[7u8; 32]);
        let addr = EndpointAddr::new(key.public());
        let url = format!("{URL_SCHEME}{}", EndpointTicket::new(addr.clone()));
        assert_eq!(parse_ticket(&url).unwrap().id, addr.id);
        let legacy = format!("{url}.{}", "ab".repeat(32));
        assert_eq!(parse_ticket(&legacy).unwrap().id, addr.id);
        assert!(parse_ticket("https://example.com").is_err());
    }

    #[test]
    fn the_protocol_is_dumbpipes() {
        assert_eq!(ALPN, b"DUMBPIPEV0");
        assert_eq!(HELLO, b"hello");
    }

    #[test]
    fn cancel_tokens_are_per_request_and_idempotent() {
        unsafe {
            let a = caos_iroh_cancel_token_new();
            let b = caos_iroh_cancel_token_new();
            assert!(!cancel_of(a).is_cancelled());
            caos_iroh_cancel_token_cancel(a);
            caos_iroh_cancel_token_cancel(a);
            assert!(cancel_of(a).is_cancelled());
            assert!(
                !cancel_of(b).is_cancelled(),
                "cancelling one token must not touch another"
            );
            // Null is accepted everywhere.
            caos_iroh_cancel_token_cancel(ptr::null());
            assert!(!cancel_of(ptr::null()).is_cancelled());
            caos_iroh_cancel_token_free(a);
            caos_iroh_cancel_token_free(b);
            caos_iroh_cancel_token_free(ptr::null_mut());
        }
    }

    #[test]
    fn connect_reports_a_bad_ticket_through_the_out_parameters() {
        unsafe {
            let url = CString::new("caos://not-a-ticket").unwrap();
            let mut status = -1;
            let mut error: *mut c_char = ptr::null_mut();
            let client =
                caos_iroh_client_connect(url.as_ptr(), 1000, ptr::null(), &mut status, &mut error);
            assert!(client.is_null());
            assert_eq!(status, CAOS_IROH_BAD_TICKET);
            assert!(!error.is_null());
            assert!(CStr::from_ptr(error).to_str().unwrap().contains("ticket"));
            caos_iroh_string_free(error);

            let mut status = -1;
            let client = caos_iroh_client_connect(
                ptr::null(),
                1000,
                ptr::null(),
                &mut status,
                ptr::null_mut(),
            );
            assert!(client.is_null());
            assert_eq!(status, CAOS_IROH_BAD_ARGUMENT);
        }
    }

    /// End to end over loopback: a relay-less iroh listener that answers one HTTP
    /// request, and the FFI client on the other side. Also proves a cancelled
    /// token aborts ITS request while another stream on the same connection
    /// completes.
    #[test]
    fn requests_round_trip_and_cancel_per_request() {
        let rt = new_runtime().unwrap();
        let (endpoint, addr) = rt.block_on(async {
            let endpoint = Endpoint::builder(presets::Minimal)
                .alpns(vec![ALPN.to_vec()])
                .relay_mode(iroh::RelayMode::Disabled)
                .bind()
                .await
                .unwrap();
            let mut addr = EndpointAddr::new(endpoint.id());
            for sock in endpoint.bound_sockets() {
                let ip = if sock.ip().is_unspecified() {
                    std::net::Ipv4Addr::LOCALHOST.into()
                } else {
                    sock.ip()
                };
                addr = addr.with_ip_addr(std::net::SocketAddr::new(ip, sock.port()));
            }
            (endpoint, addr)
        });
        // The listener: `/hang` never answers, anything else gets a fixed body.
        let listener = endpoint.clone();
        rt.spawn(async move {
            while let Some(incoming) = listener.accept().await {
                tokio::spawn(async move {
                    let Ok(connecting) = incoming.accept() else {
                        return;
                    };
                    let Ok(connection) = connecting.await else {
                        return;
                    };
                    while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                        tokio::spawn(async move {
                            let mut hello = [0u8; 5];
                            if recv.read_exact(&mut hello).await.is_err() {
                                return;
                            }
                            let mut raw = Vec::new();
                            let mut buf = [0u8; 1024];
                            while find_header_end(&raw).is_none() {
                                match AsyncReadExt::read(&mut recv, &mut buf).await {
                                    Ok(n) if n > 0 => raw.extend_from_slice(&buf[..n]),
                                    _ => return,
                                }
                            }
                            if raw.starts_with(b"GET /hang") {
                                std::future::pending::<()>().await;
                            }
                            let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
                            let _ = tokio::io::AsyncWriteExt::write_all(&mut send, reply).await;
                            let _ = send.finish();
                            // Keep the stream alive until the client has read it.
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        });
                    }
                });
            }
        });

        let url = format!("{URL_SCHEME}{}", EndpointTicket::new(addr));
        let url = CString::new(url).unwrap();
        unsafe {
            let mut status = -1;
            let mut error: *mut c_char = ptr::null_mut();
            let client = caos_iroh_client_connect(
                url.as_ptr(),
                15_000,
                ptr::null(),
                &mut status,
                &mut error,
            );
            assert!(!client.is_null(), "connect failed: status {status}");
            let client = &*client as *const CaosIrohClient;

            let get = CString::new("GET").unwrap();
            let ok_path = CString::new("/ok").unwrap();
            let mut response: *mut CaosIrohResponse = ptr::null_mut();
            let code = caos_iroh_request(
                client,
                get.as_ptr(),
                ok_path.as_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                ptr::null(),
                0,
                10_000,
                ptr::null(),
                &mut response,
                &mut error,
            );
            assert_eq!(code, CAOS_IROH_OK);
            assert_eq!((*response).status, 200);
            let body = std::slice::from_raw_parts((*response).body, (*response).body_len);
            assert_eq!(body, b"hello");
            caos_iroh_response_free(response);

            // A request that never answers, cancelled from another thread.
            let hang = CString::new("/hang").unwrap();
            let token = caos_iroh_cancel_token_new();
            let token_addr = token as usize;
            let canceller = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                caos_iroh_cancel_token_cancel(token_addr as *const CaosIrohCancelToken);
            });
            let started = std::time::Instant::now();
            let mut response: *mut CaosIrohResponse = ptr::null_mut();
            let code = caos_iroh_request(
                client,
                get.as_ptr(),
                hang.as_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                ptr::null(),
                0,
                0,
                token,
                &mut response,
                &mut error,
            );
            assert_eq!(code, CAOS_IROH_CANCELLED);
            assert!(response.is_null());
            assert!(started.elapsed() < Duration::from_secs(5));
            canceller.join().unwrap();
            caos_iroh_string_free(error);

            // A used token stays cancelled; a fresh request on the same client works.
            let mut response: *mut CaosIrohResponse = ptr::null_mut();
            let mut error: *mut c_char = ptr::null_mut();
            let code = caos_iroh_request(
                client,
                get.as_ptr(),
                ok_path.as_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                ptr::null(),
                0,
                10_000,
                token,
                &mut response,
                &mut error,
            );
            assert_eq!(code, CAOS_IROH_CANCELLED);
            caos_iroh_string_free(error);
            caos_iroh_cancel_token_free(token);

            let mut response: *mut CaosIrohResponse = ptr::null_mut();
            let mut error: *mut c_char = ptr::null_mut();
            let code = caos_iroh_request(
                client,
                get.as_ptr(),
                ok_path.as_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                ptr::null(),
                0,
                10_000,
                ptr::null(),
                &mut response,
                &mut error,
            );
            assert_eq!(
                code, CAOS_IROH_OK,
                "the client survives a cancelled request"
            );
            caos_iroh_response_free(response);

            caos_iroh_client_free(client as *mut CaosIrohClient);
        }
    }
}
