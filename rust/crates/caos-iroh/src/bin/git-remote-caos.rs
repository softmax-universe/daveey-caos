//! `git-remote-caos` — the remote helper that makes a ticket a git remote.
//!
//! git execs this for any `caos://…` URL (gitremote-helpers(7): a URL of the
//! form `<transport>://<address>` invokes `git-remote-<transport>` with the URL
//! as its second argument), so the entire client-side configuration of a caos
//! server is one line in the worktree's own `.git/config`:
//!
//! ```text
//! git remote add caos caos://<ticket>
//! ```
//!
//! Which is the point: the ticket is per-worktree state in the place git already
//! keeps per-worktree state. Nothing is shared between two checkouts, so nothing
//! can be fought over.
//!
//! WHAT THIS DOES IS LET GIT SPEAK HTTP. The server's git is smart HTTP at
//! `/info/refs`, `/git-upload-pack` and `/git-receive-pack`, like everything else
//! it serves, so this helper holds no pack protocol at all. It listens on a
//! loopback port (a [`caos_iroh::LoopbackBridge`], the same adapter `caos-iroh
//! listen` and a macOS runner use), forwards every connection git's own HTTP
//! helper makes to it over the ticket (one stream each, on one iroh connection),
//! and runs `git remote-http` against that port with git's stdio. git's HTTP
//! transport negotiates protocol v2, inflates what it compresses and chunks what
//! it streams, none of which is ours to reimplement.
//!
//! Over HTTP is also the route that carries the server's push checks (the
//! boundary validation in `server/src/git.rs`), which a direct `receive-pack`
//! on the object database never did.

// A new variant of a closed enum must be handled where it is matched
// (ENGINEERING.md, "Enforcement layers"). These lints do not reach every match;
// see "Gaps" there.
#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]

use std::process::Command;

use caos_iroh::{LoopbackBridge, Ticket};

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("git-remote-caos: {error}");
            std::process::exit(1);
        }
    }
}

fn run() -> Result<i32, String> {
    let mut args = std::env::args().skip(1);
    // git passes <remote name> <url>. A remote configured with a URL and no name
    // (`git fetch caos://…`) passes the URL for both.
    let remote = args.next().ok_or(USAGE)?;
    let url = args.next().ok_or(USAGE)?;
    let ticket = Ticket::parse(&url)?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("starting a runtime: {e}"))?;

    // Bound here, before the child exists, so the port it is told is already
    // listening. The iroh connection is made when git first uses it, not now:
    // `capabilities` and `list` do not need it to be up, and a bad ticket is
    // then reported by git's own request failing with our message on stderr.
    let bridge = runtime.block_on(LoopbackBridge::bind(ticket, 0, None))?;
    let port = bridge.port();

    let mut command = git_remote_http();
    command
        .arg(&remote)
        .arg(format!("http://127.0.0.1:{port}/"))
        // A proxy variable must not capture a loopback connection.
        .env("no_proxy", "127.0.0.1")
        .env("NO_PROXY", "127.0.0.1");
    let status = command
        .status()
        .map_err(|e| format!("running git remote-http: {e}"))?;
    // Held to here so the port stays open for the whole of git's run.
    drop(bridge);
    Ok(status.code().unwrap_or(1))
}

const USAGE: &str = "usage: git-remote-caos <remote> <caos://ticket> (git invokes this)";

/// The `git remote-http` to run. git sets `GIT_EXEC_PATH` for its helpers, which
/// is where the sibling helper is; `git` on PATH is the fallback for a person
/// running this by hand.
fn git_remote_http() -> Command {
    if let Some(dir) = std::env::var_os("GIT_EXEC_PATH") {
        let path = std::path::Path::new(&dir).join("git-remote-http");
        if path.exists() {
            return Command::new(path);
        }
    }
    let mut command = Command::new("git");
    command.arg("remote-http");
    command
}
