//! The transport end to end, over loopback and WITHOUT A RELAY.
//!
//! Both endpoints use the `Minimal` preset and the client is handed the
//! listener's bound address directly, so these tests need no relay, no DNS and
//! no network beyond the loopback interface — which is what makes them ordinary
//! unit tests rather than something that only runs against a live server.
//!
//! What they cover is the part that is easy to get wrong and invisible until a
//! real client arrives: that a stream is a TCP connection to the forwarded port,
//! that a payload survives in both directions at a size larger than any buffer
//! in the path, that HTTP framing completes without the server closing, and that
//! the listener really does speak dumbpipe's protocol — so a client that knows
//! nothing of this crate reaches it.

use std::net::SocketAddr;
use std::sync::Arc;

use caos_iroh::{Client, Server, Ticket, ALPN, HELLO};
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, SecretKey};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A listener plus the ticket that reaches it.
struct Fixture {
    ticket: Ticket,
    /// Kept alive: dropping the endpoint stops answering.
    _endpoint: Endpoint,
}

async fn listener(to: String) -> Fixture {
    listener_with(Server::new(to)).await
}

async fn listener_with(server: Server) -> Fixture {
    listener_at(server, "127.0.0.1:0".parse().unwrap()).await
}

async fn listener_at(server: Server, addr: SocketAddr) -> Fixture {
    let key = SecretKey::from_bytes(&[3u8; 32]);
    let endpoint = Endpoint::builder(presets::Minimal)
        .secret_key(key.clone())
        .alpns(vec![ALPN.to_vec()])
        .bind_addr(addr)
        .expect("bind address")
        .bind()
        .await
        .expect("bind the listener");
    let bound = *endpoint.bound_sockets().first().expect("a bound socket");
    let server = Arc::new(server);
    let accepting = endpoint.clone();
    tokio::spawn(async move {
        while let Some(incoming) = accepting.accept().await {
            let server = server.clone();
            tokio::spawn(async move {
                let _ = server.accept(incoming).await;
            });
        }
    });
    Fixture {
        ticket: Ticket {
            addr: EndpointAddr::new(key.public()).with_ip_addr(bound),
        },
        _endpoint: endpoint,
    }
}

async fn client_endpoint() -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .bind_addr("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .expect("bind address")
        .bind()
        .await
        .expect("bind the client")
}

async fn client_for(ticket: &Ticket) -> Client {
    Client::connect_on(client_endpoint().await, ticket)
        .await
        .expect("connect to the listener")
}

/// A TCP server standing in for the caos server's HTTP port: reads five bytes,
/// answers one line.
async fn echo_line_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the echo server");
    let addr = listener.local_addr().expect("local addr").to_string();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0u8; 5];
                if stream.read_exact(&mut request).await.is_ok() {
                    let _ = stream.write_all(b"pong\n").await;
                }
                let _ = stream.shutdown().await;
            });
        }
    });
    addr
}

#[tokio::test]
async fn a_stream_reaches_the_forwarded_port() {
    let to = echo_line_server().await;
    let fixture = listener(to).await;
    let client = client_for(&fixture.ticket).await;

    let (mut send, mut recv) = client.open().await.expect("open a stream");
    send.write_all(b"ping\n").await.expect("write the request");
    let mut answer = String::new();
    recv.read_to_string(&mut answer)
        .await
        .expect("read the answer");
    assert_eq!(answer, "pong\n");
}

/// THE POINT OF THE PROTOCOL: a client that has never heard of `Client`, with
/// nothing but dumbpipe's ALPN and its handshake, is served. This is what
/// `dumbpipe connect-tcp` and `iroh-vhost` do.
#[tokio::test]
async fn a_stock_dumbpipe_client_is_served() {
    let to = echo_line_server().await;
    let fixture = listener(to).await;
    let endpoint = client_endpoint().await;
    let connection = endpoint
        .connect(fixture.ticket.addr.clone(), b"DUMBPIPEV0")
        .await
        .expect("connect on dumbpipe's ALPN");
    let (mut send, mut recv) = connection.open_bi().await.expect("open a stream");
    send.write_all(b"hello").await.expect("the handshake");
    send.write_all(b"ping\n").await.expect("the request");
    let mut answer = String::new();
    recv.read_to_string(&mut answer)
        .await
        .expect("read the answer");
    assert_eq!(answer, "pong\n");
}

/// One connection, many streams: the listener serves a second stream after the
/// first, which dumbpipe's own `listen-tcp` does not, and which a client that
/// opens a stream per request depends on.
#[tokio::test]
async fn one_connection_carries_many_streams() {
    let to = echo_line_server().await;
    let fixture = listener(to).await;
    let client = client_for(&fixture.ticket).await;
    for round in 0..5 {
        let (mut send, mut recv) = client.open().await.expect("open a stream");
        send.write_all(b"ping\n").await.expect("write the request");
        let mut answer = String::new();
        recv.read_to_string(&mut answer)
            .await
            .expect("read the answer");
        assert_eq!(answer, "pong\n", "round {round}");
    }
}

/// A stream whose handshake is anything but `hello` is dropped, not forwarded:
/// whatever else speaks this ALPN gets nowhere near the backend.
#[tokio::test]
async fn a_stream_without_the_handshake_is_not_forwarded() {
    let to = echo_line_server().await;
    let fixture = listener(to).await;
    let endpoint = client_endpoint().await;
    let connection = endpoint
        .connect(fixture.ticket.addr.clone(), ALPN)
        .await
        .expect("connect");
    let (mut send, mut recv) = connection.open_bi().await.expect("open a stream");
    assert_ne!(HELLO, b"nope!");
    send.write_all(b"nope!ping\n").await.expect("write");
    let answer = tokio::time::timeout(std::time::Duration::from_secs(5), recv.read_to_end(1024))
        .await
        .ok()
        .and_then(|read| read.ok())
        .unwrap_or_default();
    assert!(answer.is_empty(), "the backend answered: {answer:?}");
}

/// A backend that is not there is answered in HTTP, because the stream carries
/// HTTP: the client reads the reason instead of a hangup.
#[tokio::test]
async fn an_unreachable_backend_is_answered_with_a_502() {
    // A port nothing listens on: bind, note it, drop.
    let dead = {
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        probe.local_addr().unwrap().to_string()
    };
    let fixture = listener(dead).await;
    let client = client_for(&fixture.ticket).await;

    let (mut send, mut recv) = client.open().await.expect("open a stream");
    send.write_all(b"GET / HTTP/1.1\r\n\r\n")
        .await
        .expect("write");
    let mut answer = String::new();
    recv.read_to_string(&mut answer).await.expect("read");
    assert!(answer.starts_with("HTTP/1.1 502"), "{answer}");
    assert!(answer.contains("connecting to"), "{answer}");
}

/// A server that reads exactly `expect` bytes and then answers with their count.
/// It says nothing until the whole payload has arrived, so a splice that stalls
/// mid-payload deadlocks instead of answering.
async fn counting_server(expect: usize) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the counting server");
    let addr = listener.local_addr().expect("local addr").to_string();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut payload = vec![0u8; expect];
                let read = stream.read_exact(&mut payload).await;
                let answer = match read {
                    Ok(n) => format!("read {n}\n"),
                    Err(error) => format!("failed {error}\n"),
                };
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });
    addr
}

/// A payload the client sends UP, larger than any buffer in the path.
///
/// This is the direction nothing else covered, and the direction that broke: a
/// fetch pulls megabytes down and worked from the first try, while a push — the
/// client writing a pack while the server says nothing until it has all of it —
/// stalled after about 11 KB against a real server.
#[tokio::test]
async fn a_large_payload_travels_up_to_the_forwarded_port() {
    const SIZE: usize = 4 * 1024 * 1024;
    let to = counting_server(SIZE).await;
    let fixture = listener(to).await;
    let client = client_for(&fixture.ticket).await;

    let (mut send, mut recv) = client.open().await.expect("open a stream");
    let payload = vec![b'x'; SIZE];
    let answer = tokio::time::timeout(std::time::Duration::from_secs(30), async move {
        send.write_all(&payload).await.expect("write the payload");
        let mut answer = String::new();
        recv.read_to_string(&mut answer)
            .await
            .expect("read the answer");
        answer
    })
    .await
    .expect("the payload is not held up mid-flight");
    assert_eq!(answer, format!("read {SIZE}\n"));
}

/// An HTTP server that answers chunked and then KEEPS THE CONNECTION OPEN, which
/// is what the caos server does for anything it streams. Returns its address.
///
/// The hold is the point: a client that framed the body by waiting for
/// end-of-stream would hang here, which is exactly how this failed the first time
/// against a real server — a `caos-cli run` that printed nothing and never
/// returned. The task keeps the socket alive until the test ends.
async fn chunked_server(body: &'static str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the chunked server");
    let addr = listener.local_addr().expect("local addr").to_string();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = [0u8; 1];
            // Wait for the request to start before answering.
            let _ = stream.read_exact(&mut request).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
            held.push(stream);
        }
    });
    addr
}

#[tokio::test]
async fn a_chunked_response_completes_without_the_server_closing() {
    let to = chunked_server("hello over a ticket").await;
    let fixture = listener(to).await;
    let client = client_for(&fixture.ticket).await;

    let (send, recv) = client.open().await.expect("open a stream");
    let request = caos_iroh::http::encode_request("GET", "/object/abc", &[], None);
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        caos_iroh::http::exchange(send, recv, "GET", request),
    )
    .await
    .expect("the response is framed, so this cannot hang")
    .expect("a response");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"hello over a ticket");
}

/// A backend that records the raw bytes of every connection it is given, then
/// answers `200` with a fixed body. The record is how the runner-only tests tell
/// what REACHED the backend, which is the whole question for a filter.
async fn recording_http_server() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the recording server");
    let addr = listener.local_addr().expect("local addr").to_string();
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let record = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let record = record.clone();
            tokio::spawn(async move {
                // Read until the peer ends its half (the filter does, after the
                // body) or the head plus declared body has arrived.
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            raw.extend_from_slice(&buf[..n]);
                            let text = String::from_utf8_lossy(&raw).into_owned();
                            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                                let want = head
                                    .lines()
                                    .find_map(|l| l.strip_prefix("Content-Length: "))
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                                    .unwrap_or(0);
                                if body.len() >= want {
                                    break;
                                }
                            }
                        }
                    }
                }
                record
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&raw).into_owned());
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, seen)
}

async fn one_request(client: &Client, request: &[u8]) -> String {
    let (mut send, mut recv) = client.open().await.expect("open a stream");
    send.write_all(request).await.expect("write the request");
    send.finish().expect("finish");
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        recv.read_to_end(1 << 20),
    )
    .await
    .expect("the filter answers")
    .unwrap_or_default();
    String::from_utf8_lossy(&answer).into_owned()
}

/// `--runner-only`: a runner's request is forwarded, with `Connection: close`.
#[tokio::test]
async fn runner_only_forwards_an_allowed_request() {
    let (to, seen) = recording_http_server().await;
    let fixture = listener_with(Server::runner_only(to)).await;
    let client = client_for(&fixture.ticket).await;

    let answer = one_request(
        &client,
        b"POST /runner/poll HTTP/1.1\r\nHost: x\r\nConnection: keep-alive\r\n\
          Content-Length: 2\r\n\r\n{}",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].starts_with("POST /runner/poll HTTP/1.1\r\n"),
        "{}",
        seen[0]
    );
    assert!(seen[0].contains("Connection: close\r\n"), "{}", seen[0]);
    assert!(!seen[0].contains("keep-alive"), "{}", seen[0]);
    assert!(seen[0].ends_with("\r\n\r\n{}"), "{}", seen[0]);
}

/// `--runner-only`: a client-only path is answered 403 by the listener and the
/// backend never sees it.
#[tokio::test]
async fn runner_only_refuses_a_client_path_without_reaching_the_backend() {
    let (to, seen) = recording_http_server().await;
    let fixture = listener_with(Server::runner_only(to)).await;
    let client = client_for(&fixture.ticket).await;

    for path in ["/mcp", "/secrets/push", "/submit"] {
        let request = format!("POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n");
        let answer = one_request(&client, request.as_bytes()).await;
        assert!(answer.starts_with("HTTP/1.1 403"), "{path}: {answer}");
    }
    assert!(seen.lock().unwrap().is_empty(), "the backend was reached");
}

/// `--runner-only`: a second request pipelined behind an allowed one is not
/// forwarded -- it is the smuggling shape the single-request rule exists for.
#[tokio::test]
async fn runner_only_does_not_forward_a_pipelined_second_request() {
    let (to, seen) = recording_http_server().await;
    let fixture = listener_with(Server::runner_only(to)).await;
    let client = client_for(&fixture.ticket).await;

    let answer = one_request(
        &client,
        b"POST /runner/result HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}\
          POST /mcp HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(!seen[0].contains("/mcp"), "{}", seen[0]);
}

/// `--runner-only`: a chunked request body is refused, because the filter frames
/// a body by `Content-Length` alone.
#[tokio::test]
async fn runner_only_refuses_a_chunked_body() {
    let (to, seen) = recording_http_server().await;
    let fixture = listener_with(Server::runner_only(to)).await;
    let client = client_for(&fixture.ticket).await;

    let answer = one_request(
        &client,
        b"POST /object/ HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n\
          0\r\n\r\n",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 411"), "{answer}");
    assert!(seen.lock().unwrap().is_empty());
}

/// `--runner-only`: a large body is carried in full, in order.
#[tokio::test]
async fn runner_only_carries_a_large_body() {
    let (to, seen) = recording_http_server().await;
    let fixture = listener_with(Server::runner_only(to)).await;
    let client = client_for(&fixture.ticket).await;

    const SIZE: usize = 512 * 1024;
    let mut request =
        format!("POST /object/ HTTP/1.1\r\nHost: x\r\nContent-Length: {SIZE}\r\n\r\n").into_bytes();
    request.extend(std::iter::repeat_n(b'z', SIZE));
    let answer = one_request(&client, &request).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].matches('z').count(), SIZE);
}

/// `--runner-only`: a whole runner cycle -- poll, fetch an object, check one,
/// push one, report a result, and git's ref advertisement -- goes through, each
/// as its own request on its own stream, and the query string reaches the backend.
#[tokio::test]
async fn runner_only_carries_a_whole_runner_cycle() {
    let (to, seen) = recording_http_server().await;
    let fixture = listener_with(Server::runner_only(to)).await;
    let client = client_for(&fixture.ticket).await;

    let cycle: [(&str, &str, &str); 8] = [
        ("POST", "/runner/poll", "{}"),
        ("GET", "/object/0123abcd", ""),
        ("HEAD", "/object/0123abcd", ""),
        ("POST", "/object/", "blob"),
        ("POST", "/runner/result", "{}"),
        ("POST", "/runner/lease", "{}"),
        ("GET", "/info/refs?service=git-upload-pack", ""),
        ("POST", "/git-upload-pack", "0000"),
    ];
    for (method, path, body) in cycle {
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let answer = one_request(&client, request.as_bytes()).await;
        assert!(
            answer.starts_with("HTTP/1.1 200"),
            "{method} {path}: {answer}"
        );
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), cycle.len(), "{seen:?}");
    for ((method, path, _), got) in cycle.iter().zip(seen.iter()) {
        assert!(
            got.starts_with(&format!("{method} {path} HTTP/1.1\r\n")),
            "{method} {path}: {got}"
        );
    }
}

/// `--runner-only`: a head with a bare LF hiding a `Transfer-Encoding`, and a
/// percent-encoded path to `/mcp`, are both refused without reaching the backend.
#[tokio::test]
async fn runner_only_refuses_a_head_the_backend_might_read_differently() {
    let (to, seen) = recording_http_server().await;
    let fixture = listener_with(Server::runner_only(to)).await;
    let client = client_for(&fixture.ticket).await;

    let hidden = one_request(
        &client,
        b"POST /object/ HTTP/1.1\r\nX: a\nTransfer-Encoding: chunked\r\n\r\n",
    )
    .await;
    assert!(hidden.starts_with("HTTP/1.1 400"), "{hidden}");
    let encoded = one_request(
        &client,
        b"GET /object/%2e%2e/mcp HTTP/1.1\r\nHost: x\r\n\r\n",
    )
    .await;
    assert!(encoded.starts_with("HTTP/1.1 403"), "{encoded}");
    assert!(seen.lock().unwrap().is_empty(), "the backend was reached");
}

/// The bridge turns a keep-alive client into a close one, so there is no second
/// request on the connection to go out without the token.
#[tokio::test]
async fn a_loopback_bridge_forces_connection_close_when_it_injects() {
    let (to, seen) = recording_http_server().await;
    let fixture = listener(to).await;
    let bridge = caos_iroh::LoopbackBridge::bind_on(
        client_for(&fixture.ticket).await,
        0,
        Some("sekrit".into()),
    )
    .await
    .expect("bind the bridge");

    let mut socket = tokio::net::TcpStream::connect(bridge.addr())
        .await
        .expect("connect to the bridge");
    socket
        .write_all(
            b"GET /ref HTTP/1.1\r\nHost: x\r\nConnection: keep-alive\r\n\
              Keep-Alive: timeout=5\r\n\r\n",
        )
        .await
        .expect("write");
    let mut answer = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        socket.read_to_string(&mut answer),
    )
    .await
    .expect("the bridge answers")
    .expect("read");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].contains("Connection: close\r\n"), "{}", seen[0]);
    assert!(!seen[0].contains("keep-alive"), "{}", seen[0]);
    assert!(
        seen[0].contains("Authorization: Bearer sekrit\r\n"),
        "{}",
        seen[0]
    );
}

/// The bridge: a plain HTTP client on a loopback port reaches the server through
/// the ticket, and `Authorization: Bearer` is added when the caller sent none.
#[tokio::test]
async fn a_loopback_bridge_carries_http_and_injects_the_bearer() {
    let (to, seen) = recording_http_server().await;
    let fixture = listener(to).await;
    // On the relay-less client the other tests use: `LoopbackBridge::bind` dials
    // with `Client::connect`, which wants the OS trust store.
    let bridge = caos_iroh::LoopbackBridge::bind_on(
        client_for(&fixture.ticket).await,
        0,
        Some("sekrit".into()),
    )
    .await
    .expect("bind the bridge");

    let mut socket = tokio::net::TcpStream::connect(bridge.addr())
        .await
        .expect("connect to the bridge");
    socket
        .write_all(b"POST /runner/poll HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}")
        .await
        .expect("write");
    let mut answer = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        socket.read_to_string(&mut answer),
    )
    .await
    .expect("the bridge answers")
    .expect("read");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].contains("Authorization: Bearer sekrit\r\n"),
        "{}",
        seen[0]
    );
    assert!(seen[0].ends_with("\r\n\r\n{}"), "{}", seen[0]);
    assert!(bridge.url().starts_with("http://127.0.0.1:"));
}

async fn ping_through(bridge: &caos_iroh::LoopbackBridge) -> String {
    let mut socket = tokio::net::TcpStream::connect(bridge.addr())
        .await
        .expect("connect to the bridge");
    let mut answer = String::new();
    let exchange = async {
        socket.write_all(b"ping\n").await?;
        socket.read_to_string(&mut answer).await
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), exchange).await;
    answer
}

/// The server restarts under a bridge that has a connection to it. The bridge
/// dials again; it used to keep the dead connection for the rest of its life.
#[tokio::test]
async fn a_loopback_bridge_survives_a_restart_of_the_server() {
    let to = echo_line_server().await;
    let first = listener(to.clone()).await;
    let at = *first._endpoint.bound_sockets().first().expect("a socket");
    let bridge = caos_iroh::LoopbackBridge::bind_dialling(
        client_endpoint().await,
        first.ticket.clone(),
        0,
        None,
    )
    .await
    .expect("bind the bridge");
    assert_eq!(ping_through(&bridge).await, "pong\n");

    first._endpoint.close().await;
    drop(first);
    let _second = listener_at(Server::new(to), at).await;
    let mut answer = String::new();
    for _ in 0..20 {
        answer = ping_through(&bridge).await;
        if !answer.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert_eq!(answer, "pong\n");
}
