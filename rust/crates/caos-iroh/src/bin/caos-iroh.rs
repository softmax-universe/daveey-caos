//! The server end of the `caos://` transport, plus a stdio pipe for driving it
//! by hand.
//!
//! ```text
//! caos-iroh serve --state <dir> --to <host:port> --relay <url> [--port <n>] [--runner-only]
//!                 [--known-clients <file> | --known-clients-report <file>]
//! caos-iroh listen [--ticket-file <path> | <url>] [--bind <addr:port>] [--port <n>]
//!                  [--bearer-file <path>] [--url-file <path>] [--key-file <path>]
//! caos-iroh id --key-file <path>
//! caos-iroh ticket --state <dir>
//! caos-iroh pipe <url>
//! ```
//!
//! `serve --runner-only` is the ticket for a runner on another machine: each
//! stream is ONE HTTP/1.1 request, checked against the paths a runner and its
//! workers use (see `caos_iroh::filter`) and refused with a 403 otherwise, so the
//! ticket does not reach `/mcp` or `/secrets/push`. `listen` is its other end: a
//! loopback port that forwards to a ticket (a `caos_iroh::LoopbackBridge`), for
//! a program that can dial `http://127.0.0.1:<port>` and nothing else.
//!
//! `serve` runs beside a caos server — as a member of the stack group, so it
//! shares the server's lifetime and its log directory. It speaks dumbpipe's
//! protocol (see `caos_iroh`): every stream it accepts is a TCP connection to
//! `--to`, the server's own HTTP port, so `/object`, `/run`, `/mcp` and git
//! smart HTTP (`/info/refs`, `/git-upload-pack`, `/git-receive-pack`) all work
//! unchanged, and the ticket it prints is one `dumbpipe connect-tcp` accepts.
//!
//! `--state` holds `key`, the endpoint's identity (0600, created on first use),
//! and the `ticket` this serving publishes. Persisting the key is what makes a
//! ticket durable: a new one would invalidate every remote URL already in
//! someone's `.git/config`.

// A new variant of a closed enum must be handled where it is matched
// (ENGINEERING.md, "Enforcement layers"). These lints do not reach every match;
// see "Gaps" there.
#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use caos_iroh::known::KnownClients;
use caos_iroh::{load_or_create_secret, splice, Admission, Server, Ticket, ALPN, ONLINE_TIMEOUT};
use iroh::SecretKey;

const USAGE: &str = "\
usage:
  caos-iroh serve --state <dir> --to <host:port> --relay <url>
                  [--port <n>] [--advertise <host:port> ...] [--runner-only]
                  [--known-clients <file> | --known-clients-report <file>]
  caos-iroh listen [--ticket-file <path> | <caos://ticket>] [--bind <addr:port>]
                   [--port <n>] [--bearer-file <path>] [--url-file <path>]
                   [--key-file <path>]
  caos-iroh id --key-file <path>
  caos-iroh ticket --state <dir>
  caos-iroh pipe <url>
  caos-iroh probe <url> [seconds]

  serve   answer dumbpipe streams: each is a TCP connection to --to, on UDP
          --port (default 11204; a FIXED port is what keeps the ticket stable).
          Writes the ticket to <dir>/ticket and prints it.
          --relay is the relay clients reach this endpoint through, and is
          REQUIRED: n0's are never used, and a default would mint a ticket
          that looks right and reaches nothing. `http://<host>/` is fine
          (port 80 or 443 and nothing else).
          --advertise REPLACES the addresses it finds for itself with ones it
          cannot discover — a published container port, say. Repeatable; it
          never removes the relays, so a client always has a way in.
          --runner-only answers ONE HTTP/1.1 request per stream and only the
          paths a runner and its workers use (/runner/*, /object, /ref, /run,
          /eval, /status, /sub-run, /trace/*, git smart HTTP), plus GET
          /usage for Cogora; anything else is a 403 and never reaches the server. Mint a ticket for a runner
          host with it, so that host cannot reach /mcp or /secrets/push.
          --known-clients lets in only the clients the file lists, one
          `<endpoint id> <name>` a line; the ticket alone is then not enough. It
          is read again when it changes. A missing or broken file lets NOBODY
          in. --known-clients-report lets everyone in and logs who would have
          been refused.
  listen  bind a loopback port (default: any free one) and forward every
          connection to the ticket, so a program that only dials
          http://127.0.0.1:<port> reaches the server. The ticket is a
          capability, so prefer --ticket-file (read once, whitespace trimmed)
          to the positional form: an argument shows in `ps`, a file does not.
          Exactly one of the two is required. --bind <addr:port> names the
          loopback address to bind (e.g. 127.0.0.1:0 for any free port); a
          non-loopback address is refused, and --port is --bind's shorthand
          for 127.0.0.1:<port>, so the two are mutually exclusive.
          --bearer-file adds
          `Authorization: Bearer <contents>` to requests that carry none.
          --url-file writes the bridge's http:// URL there once it is bound
          (0600), for whatever is waiting on it. Runs until killed.
          --key-file keeps this client's key there (created 0600 on first use),
          so that it has the same id each time, for a server that lets in only
          known clients. One running process per key file.
  id      print the id of the client that uses --key-file, for the server's
          list. Creates the key if there is none. Connects to nothing.
  ticket  print the ticket, for handing to a client.
  probe   report how a client reaches that server, once a second: a RELAY path
          costs a round trip to the relay on every request.
  pipe    splice stdin/stdout to one stream: a raw TCP connection to the
          server's HTTP port, for asking it a question by hand.
";

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("caos-iroh: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("serve") => serve(Options::parse(args)?).await,
        Some("ticket") => ticket(Options::parse(args)?),
        Some("id") => id(args),
        Some("listen") => listen(ListenOptions::parse(args)?).await,
        Some("probe") => {
            let url = args.next().ok_or_else(|| USAGE.to_string())?;
            let seconds = match args.next() {
                Some(raw) => raw
                    .parse()
                    .map_err(|error| format!("probe seconds {raw:?}: {error}"))?,
                None => 30,
            };
            probe(&url, seconds).await
        }
        Some("pipe") => {
            let url = args.next().ok_or_else(|| USAGE.to_string())?;
            pipe(&url).await
        }
        _ => Err(USAGE.to_string()),
    }
}

/// Flags shared by `serve` and `ticket`.
#[derive(Default)]
struct Options {
    /// Addresses to put in the ticket INSTEAD of the ones the endpoint discovers,
    /// for a listener whose own view of itself is not what clients can reach.
    advertise: Vec<std::net::SocketAddr>,
    /// UDP port for the endpoint. None means `caos_iroh::DEFAULT_PORT`.
    port: Option<u16>,
    state: Option<PathBuf>,
    to: Option<String>,
    /// The relay clients reach this endpoint through. Required for `serve`; see
    /// `caos_iroh::endpoint_builder` for why it has no default.
    relay: Option<iroh::RelayUrl>,
    /// `serve --runner-only`: answer only a runner's requests, one per stream.
    runner_only: bool,
    /// `serve --known-clients`: let in only the clients this file lists.
    known_clients: Option<PathBuf>,
    /// `serve --known-clients-report`: log the ones it does not list.
    known_clients_report: Option<PathBuf>,
}

impl Options {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut options = Options::default();
        let mut args = args.peekable();
        while let Some(arg) = args.next() {
            let mut value = || {
                args.next()
                    .ok_or_else(|| format!("{arg} needs a value\n{USAGE}"))
            };
            match arg.as_str() {
                "--state" => options.state = Some(value()?.into()),
                "--to" => options.to = Some(value()?),
                "--runner-only" => options.runner_only = true,
                "--known-clients" => options.known_clients = Some(value()?.into()),
                "--known-clients-report" => {
                    options.known_clients_report = Some(value()?.into());
                }
                "--relay" => {
                    let raw = value()?;
                    let url = raw
                        .parse()
                        .map_err(|error| format!("--relay {raw:?}: {error}\n{USAGE}"))?;
                    options.relay = Some(url);
                }
                "--port" => {
                    let raw = value()?;
                    let port = raw
                        .parse()
                        .map_err(|error| format!("--port {raw:?}: {error}\n{USAGE}"))?;
                    options.port = Some(port);
                }
                "--advertise" => {
                    let raw = value()?;
                    let addr = raw
                        .parse()
                        .map_err(|error| format!("--advertise {raw:?}: {error}\n{USAGE}"))?;
                    options.advertise.push(addr);
                }
                other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
            }
        }
        Ok(options)
    }

    /// Whom to let in.
    fn admission(&self) -> Result<Admission, String> {
        match (&self.known_clients, &self.known_clients_report) {
            (Some(_), Some(_)) => Err(format!(
                "--known-clients and --known-clients-report are mutually exclusive\n{USAGE}"
            )),
            (Some(path), None) => Ok(Admission::Enforce(KnownClients::new(path))),
            (None, Some(path)) => Ok(Admission::Report(KnownClients::new(path))),
            (None, None) => Ok(Admission::Everyone),
        }
    }

    fn state(&self) -> Result<&Path, String> {
        self.state
            .as_deref()
            .ok_or_else(|| format!("--state is required\n{USAGE}"))
    }

    /// The relay to be reached through. No default, and no fallback to n0's:
    /// see `caos_iroh::endpoint_builder`.
    fn relay(&self) -> Result<&iroh::RelayUrl, String> {
        self.relay.as_ref().ok_or_else(|| {
            format!(
                "--relay is required: it is the relay clients reach this endpoint\n  \
                 through, and n0's are never used -- a cloud container's setup phase\n  \
                 answers 503 for all seven of them. Run `iroh-relay --dev` on a host\n  \
                 of your own, on port 80 or 443, and name it here.\n{USAGE}"
            )
        })
    }

    /// The persisted identity, created on first use.
    fn identity(&self) -> Result<SecretKey, String> {
        load_or_create_secret(&self.state()?.join("key"))
    }

    /// The UDP port to bind. `0` asks the kernel for a free one and gives up a
    /// stable ticket in exchange — see `caos_iroh::DEFAULT_PORT`.
    fn port(&self) -> u16 {
        self.port.unwrap_or(caos_iroh::DEFAULT_PORT)
    }

    /// Where `serve` publishes the ticket and `ticket` reads it. ONE PATH rather
    /// than a flag, so the two subcommands cannot disagree about it.
    fn ticket_file(&self) -> Result<PathBuf, String> {
        Ok(self.state()?.join("ticket"))
    }
}

/// Bind an iroh endpoint for a listener: the given identity and ALPN, on a
/// FIXED UDP port (both families) when one was named, over the relay
/// `options.relay()` names. Shared by `serve` and `relay` -- the ALPN is the
/// only thing that differs between what they bind.
async fn bind_endpoint(
    options: &Options,
    key: SecretKey,
    alpn: &[u8],
) -> Result<(iroh::Endpoint, iroh::RelayUrl), String> {
    let relay = options.relay()?.clone();
    let mut builder = caos_iroh::endpoint_builder(&relay)?
        .secret_key(key)
        .alpns(vec![alpn.to_vec()]);
    // A FIXED PORT, so the addresses this endpoint advertises are the same ones
    // after a restart — which is what lets the ticket carry them (see
    // DEFAULT_PORT). Both families, or the v6 half would still drift.
    let port = options.port();
    if port != 0 {
        builder = builder
            .bind_addr(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port))
            .map_err(|e| format!("binding UDP port {port}: {e}"))?
            .bind_addr(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0))
            .map_err(|e| format!("binding UDP port {port} (v6): {e}"))?;
    }
    let endpoint = builder
        .bind()
        .await
        .map_err(|e| format!("binding an iroh endpoint: {e}"))?;
    // Wait for our own addresses before minting a ticket, so the one printed
    // carries a relay a client can reach immediately rather than relying on
    // DNS discovery. Not fatal if it times out: the endpoint id in the ticket
    // resolves on its own, it just may take a first-connection detour.
    if tokio::time::timeout(ONLINE_TIMEOUT, endpoint.online())
        .await
        .is_err()
    {
        eprintln!("caos-iroh: warning: no relay yet; the ticket may take longer to resolve");
    }
    Ok((endpoint, relay))
}

/// Compute the ticket address per `--advertise`, write it to `<state>/ticket`,
/// and return its direct/relay strings for logging. Shared by
/// `serve` and `relay` — see the long comment this was lifted from in
/// `serve`'s git history for why nothing here infers an address.
fn mint_ticket(
    options: &Options,
    endpoint: &iroh::Endpoint,
    relay: iroh::RelayUrl,
) -> Result<(Vec<String>, Vec<String>), String> {
    // THE RELAY GOES IN WHETHER OR NOT IT HAS BEEN REACHED — see `serve`'s own
    // comment for why `addr()` alone is not enough here.
    let discovered = if endpoint.addr().relay_urls().any(|u| *u == relay) {
        endpoint.addr()
    } else {
        endpoint.addr().with_relay_url(relay)
    };
    // NO `--advertise`, NO ADDRESSES: an endpoint's view of itself in a
    // container reaches it from nowhere and changes on every recreation.
    let addr = if options.advertise.is_empty() {
        let mut addr = iroh::EndpointAddr::new(discovered.id);
        for relay in discovered.relay_urls() {
            addr = addr.with_relay_url(relay.clone());
        }
        addr
    } else {
        let mut addr = iroh::EndpointAddr::new(discovered.id);
        for relay in discovered.relay_urls() {
            addr = addr.with_relay_url(relay.clone());
        }
        for extra in &options.advertise {
            addr = addr.with_ip_addr(*extra);
        }
        addr
    };
    let direct: Vec<String> = addr.ip_addrs().map(|a| a.to_string()).collect();
    let relays: Vec<String> = addr.relay_urls().map(|u| u.to_string()).collect();
    let ticket = Ticket { addr };
    // WRITTEN BEFORE THE FIRST ACCEPT, so whatever brought this process up can
    // wait on the file and then hand the ticket out. 0600 like the key it
    // names.
    let path = options.ticket_file()?;
    caos_iroh::write_private(&path, &format!("{}\n", ticket.to_url()), true)?;
    Ok((direct, relays))
}

async fn serve(options: Options) -> Result<(), String> {
    let key = options.identity()?;
    let to = options
        .to
        .clone()
        .ok_or_else(|| format!("--to is required\n{USAGE}"))?;
    let server = if options.runner_only {
        Server::runner_only(to)
    } else {
        Server::new(to)
    };
    let server = Arc::new(server.admitting(options.admission()?));
    let (endpoint, relay) = bind_endpoint(&options, key, ALPN).await?;
    let (direct, relays) = mint_ticket(&options, &endpoint, relay)?;
    // REPORTED FROM THE TICKET, not from the endpoint: with `--advertise` the
    // two differ, and the ticket's set is the one clients act on. An empty one
    // means every client is relayed wherever it sits — worth saying out loud,
    // because the only other symptom is that everything is slow.
    eprintln!(
        "caos-iroh: serving {}{}",
        server.to,
        if server.runner_only {
            " (runner-only: one request per stream, runner paths only)"
        } else {
            ""
        }
    );
    match &server.admission {
        Admission::Everyone => {}
        Admission::Report(known) => eprintln!(
            "caos-iroh: logging the clients that {} does not list; everyone gets in",
            known.path().display()
        ),
        Admission::Enforce(known) => eprintln!(
            "caos-iroh: only the clients that {} lists get in",
            known.path().display()
        ),
    }
    if direct.is_empty() {
        eprintln!("caos-iroh: ticket has no direct addresses — every client will be relayed");
    } else {
        eprintln!("caos-iroh: ticket addresses: {}", direct.join(" "));
    }
    eprintln!("caos-iroh: relays: {}", relays.join(" "));
    // THE FILE, NEVER THE TICKET, and not the endpoint id either: with the relay
    // above it is all a ticket says. Whoever holds one gets in, and a log is read
    // and copied by people and programs that were never meant to.
    eprintln!(
        "caos-iroh: ticket written to {}",
        options.ticket_file()?.display()
    );

    while let Some(incoming) = endpoint.accept().await {
        let server = server.clone();
        tokio::spawn(async move {
            if let Err(error) = server.accept(incoming).await {
                // A connection failing is ordinary — a client went away, a
                // stale ticket, a probe. Log it and keep serving.
                eprintln!("caos-iroh: connection: {error}");
            }
        });
    }
    // An ERROR, not a quiet end: the loop only ends when the endpoint is gone,
    // and a ticket that no longer answers is exactly the failure worth being
    // loud about. As a stack member this also takes the group down with a
    // reason, rather than exiting 0 and leaving `serve` to guess.
    Err("the iroh endpoint stopped accepting connections".to_string())
}

/// Print the ticket for handing to a client.
///
/// READ FROM THE FILE `serve` WROTE, and DELIBERATELY WITHOUT BINDING an
/// endpoint. The key is the endpoint's identity, so binding a second endpoint on
/// it would publish this process's addresses over the live listener's and make
/// the running server harder to reach — asking for a ticket must not degrade the
/// thing the ticket is for.
///
/// Falls back to an id-only ticket when the file is absent (nothing has served
/// from this state yet). That still resolves through discovery; it just carries
/// no relay hint, so the first connection may take a detour.
fn ticket(options: Options) -> Result<(), String> {
    let path = options.ticket_file()?;
    match std::fs::read_to_string(&path) {
        Ok(url) => {
            println!("{}", url.trim());
            return Ok(());
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("reading {}: {error}", path.display()));
        }
        Err(_) => {}
    }
    let key = options.identity()?;
    let ticket = Ticket {
        addr: iroh::EndpointAddr::new(key.public()),
    };
    println!("{}", ticket.to_url());
    Ok(())
}

/// `id --key-file <path>`: what to write on the server's list for this client.
fn id(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    match (args.next().as_deref(), args.next(), args.next()) {
        (Some("--key-file"), Some(path), None) => {
            println!("{}", load_or_create_secret(Path::new(&path))?.public());
            Ok(())
        }
        _ => Err(format!(
            "id needs --key-file <path> and nothing else\n{USAGE}"
        )),
    }
}

/// Flags for `listen`.
#[derive(Debug, Default, PartialEq, Eq)]
struct ListenOptions {
    /// The ticket as a positional argument: the legacy form, visible in `ps`.
    url: Option<String>,
    /// A file holding the ticket, so the secret stays out of argv.
    ticket_file: Option<PathBuf>,
    /// Loopback address to bind (`--bind`, or `--port` as 127.0.0.1:<port>).
    bind: Option<SocketAddr>,
    /// A file holding the bearer token to inject into requests that carry none.
    bearer_file: Option<PathBuf>,
    /// Where to write the bridge's `http://` URL once it is bound.
    url_file: Option<PathBuf>,
    /// A file holding this client's key, so that it keeps one id.
    key_file: Option<PathBuf>,
}

impl ListenOptions {
    /// Parse everything after `listen`. The positional ticket may sit anywhere
    /// among the flags (it was always first; nothing requires that now).
    fn parse(args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut options = ListenOptions::default();
        let mut port: Option<u16> = None;
        let mut args = args;
        while let Some(arg) = args.next() {
            let mut value = || {
                args.next()
                    .ok_or_else(|| format!("{arg} needs a value\n{USAGE}"))
            };
            match arg.as_str() {
                "--port" => {
                    let raw = value()?;
                    port = Some(
                        raw.parse()
                            .map_err(|error| format!("--port {raw:?}: {error}\n{USAGE}"))?,
                    );
                }
                "--bind" => {
                    let raw = value()?;
                    let addr: SocketAddr = raw
                        .parse()
                        .map_err(|error| format!("--bind {raw:?}: {error}\n{USAGE}"))?;
                    if !addr.ip().is_loopback() {
                        return Err(format!(
                            "--bind {raw:?}: only a loopback address is allowed, because the \
                             bridge forwards to the ticket and can inject a bearer token\n{USAGE}"
                        ));
                    }
                    if options.bind.replace(addr).is_some() {
                        return Err(format!("--bind given twice\n{USAGE}"));
                    }
                }
                "--ticket-file" => options.ticket_file = Some(value()?.into()),
                "--bearer-file" => options.bearer_file = Some(value()?.into()),
                "--url-file" => options.url_file = Some(value()?.into()),
                "--key-file" => options.key_file = Some(value()?.into()),
                other if other.starts_with("--") => {
                    return Err(format!("unknown argument {other:?}\n{USAGE}"))
                }
                // The positional ticket. Its value is NOT echoed on error: it
                // is the secret this subcommand exists to keep out of logs.
                _ => {
                    if options.url.replace(arg).is_some() {
                        return Err(format!("only one ticket may be given\n{USAGE}"));
                    }
                }
            }
        }
        if let Some(port) = port {
            if options.bind.is_some() {
                return Err(format!("--port and --bind are mutually exclusive\n{USAGE}"));
            }
            options.bind = Some(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
        }
        match (&options.url, &options.ticket_file) {
            (None, None) => Err(format!(
                "listen needs a ticket: --ticket-file <path> or a positional <caos://ticket>\n{USAGE}"
            )),
            (Some(_), Some(_)) => Err(format!(
                "give the ticket as --ticket-file or as a positional argument, not both\n{USAGE}"
            )),
            _ => Ok(options),
        }
    }

    /// The ticket URL, from the file (whitespace trimmed) or the argument.
    fn ticket_url(&self) -> Result<String, String> {
        match (&self.ticket_file, &self.url) {
            (Some(path), _) => {
                let text = std::fs::read_to_string(path)
                    .map_err(|e| format!("reading {}: {e}", path.display()))?;
                let url = text.trim();
                if url.is_empty() {
                    return Err(format!("{} is empty", path.display()));
                }
                Ok(url.to_string())
            }
            (None, Some(url)) => Ok(url.clone()),
            (None, None) => Err(format!("listen needs a ticket\n{USAGE}")),
        }
    }
}

/// `listen`: a loopback port that is the ticket, until killed.
///
/// The bearer token is read from a FILE, never an argument, so it does not show
/// in `ps`; and read once, at start, so a rotated token needs a restart (which
/// launchd or the stack supervisor does for a process that exits). The ticket
/// can come the same way (`--ticket-file`).
async fn listen(options: ListenOptions) -> Result<(), String> {
    let url = options.ticket_url()?;
    // Not `Ticket::parse(&url)?` bare: its error quotes the input, and a ticket
    // read from a file must not land in a log.
    let ticket = Ticket::parse(&url).map_err(|_| match (&options.ticket_file, &options.url) {
        (Some(path), _) => format!("{} does not hold a valid caos:// ticket", path.display()),
        _ => format!("the ticket argument is not a valid caos:// ticket\n{USAGE}"),
    })?;
    let bearer = match &options.bearer_file {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("reading {}: {e}", path.display()))?;
            let token = text.trim().to_string();
            if token.is_empty() {
                return Err(format!("{} is empty", path.display()));
            }
            Some(token)
        }
        None => None,
    };
    let bind = options
        .bind
        .unwrap_or_else(|| SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
    let key = options
        .key_file
        .as_deref()
        .map(load_or_create_secret)
        .transpose()?;
    let bridge = caos_iroh::LoopbackBridge::bind_addr(ticket, bind, bearer, key).await?;
    let bridge_url = bridge.url();
    // WRITTEN AFTER THE BIND, so whatever waits on the file finds a port that is
    // already accepting. 0600 and replaced, like the ticket file.
    if let Some(path) = &options.url_file {
        caos_iroh::write_private(path, &format!("{bridge_url}\n"), true)?;
    }
    eprintln!("caos-iroh: listening on {bridge_url}");
    // The accept loop runs on the runtime; this just keeps the process alive.
    std::future::pending::<()>().await;
    drop(bridge);
    Ok(())
}

/// Splice stdin/stdout to one stream: a raw TCP connection to the server's HTTP
/// port. For asking a server a question by hand with a request typed into stdin.
async fn pipe(url: &str) -> Result<(), String> {
    let ticket = Ticket::parse(url)?;
    let client = caos_iroh::Client::connect(&ticket).await?;
    let (send, recv) = client.open().await?;
    splice(send, recv, tokio::io::stdin(), tokio::io::stdout()).await
}

/// `probe <url> [seconds]` — how does this client reach that server, and does it
/// get better?
///
/// The one question behind every "the ticket is slow" report: a relayed path
/// costs a round trip to the relay on EVERY request, and a run is a chain of
/// them. This keeps ONE connection open and sends a request a second on it,
/// reporting the path whenever it changes, with the time since connect — so "starts relayed and upgrades"
/// and "relayed for ever" tell themselves apart, which no single measurement
/// can.
async fn probe(url: &str, seconds: u64) -> Result<(), String> {
    let ticket = Ticket::parse(url)?;
    let client = caos_iroh::Client::connect(&ticket).await?;
    eprintln!("caos-iroh: probing for {seconds}s, one request a second");
    let started = std::time::Instant::now();
    let deadline = started + std::time::Duration::from_secs(seconds);
    let mut last = String::new();
    while std::time::Instant::now() < deadline {
        // WITH TRAFFIC ON IT, because an idle connection proves nothing: a path
        // is upgraded while there is something to move.
        match client.open().await {
            Ok((send, recv)) => {
                let request = caos_iroh::http::encode_request("GET", "/", &[], None);
                if let Err(error) = caos_iroh::http::exchange(send, recv, "GET", request).await {
                    eprintln!("caos-iroh: request failed: {error}");
                }
            }
            Err(error) => eprintln!("caos-iroh: stream failed: {error}"),
        }
        let now = client.path_description();
        if now != last {
            eprintln!("caos-iroh: +{:.2}s {now}", started.elapsed().as_secs_f64());
            last = now;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    eprintln!("caos-iroh: final: {}", client.path_description());
    client.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<ListenOptions, String> {
        ListenOptions::parse(args.iter().map(|a| a.to_string()))
    }

    #[test]
    fn legacy_positional_still_parses() {
        let o = parse(&[
            "caos://abc",
            "--port",
            "8123",
            "--bearer-file",
            "/b",
            "--url-file",
            "/u",
        ])
        .unwrap();
        assert_eq!(o.url.as_deref(), Some("caos://abc"));
        assert_eq!(o.ticket_file, None);
        assert_eq!(o.bind, Some("127.0.0.1:8123".parse().unwrap()));
        assert_eq!(o.bearer_file, Some("/b".into()));
        assert_eq!(o.url_file, Some("/u".into()));
        assert_eq!(parse(&["caos://abc"]).unwrap().bind, None);
    }

    #[test]
    fn ticket_file_and_bind() {
        let o = parse(&[
            "--ticket-file",
            "/t",
            "--bind",
            "127.0.0.1:0",
            "--url-file",
            "/u",
        ])
        .unwrap();
        assert_eq!(o.url, None);
        assert_eq!(o.ticket_file, Some("/t".into()));
        assert_eq!(o.bind, Some("127.0.0.1:0".parse().unwrap()));
    }

    #[test]
    fn missing_ticket_is_an_error() {
        let e = parse(&[]).unwrap_err();
        assert!(e.contains("listen needs a ticket"), "{e}");
        let e = parse(&["--bind", "127.0.0.1:0"]).unwrap_err();
        assert!(e.contains("listen needs a ticket"), "{e}");
    }

    #[test]
    fn rejects_ambiguous_and_unsafe_forms() {
        assert!(parse(&["caos://abc", "--ticket-file", "/t"]).is_err());
        assert!(parse(&[
            "--ticket-file",
            "/t",
            "--port",
            "1",
            "--bind",
            "127.0.0.1:2"
        ])
        .is_err());
        assert!(parse(&["--ticket-file", "/t", "--bind", "0.0.0.0:0"]).is_err());
        assert!(parse(&["--ticket-file", "/t", "--bind", "nonsense"]).is_err());
        assert!(parse(&["--ticket-file"]).is_err());
        assert!(parse(&["--ticket-file", "/t", "--frobnicate"]).is_err());
        assert!(parse(&["caos://a", "caos://b"]).is_err());
    }

    #[test]
    fn ticket_file_is_trimmed_and_must_not_be_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ticket");
        std::fs::write(&path, "  caos://abc\n\n").unwrap();
        let o = parse(&["--ticket-file", path.to_str().unwrap()]).unwrap();
        assert_eq!(o.ticket_url().unwrap(), "caos://abc");
        std::fs::write(&path, " \n").unwrap();
        assert!(o.ticket_url().unwrap_err().contains("is empty"));
    }
}
