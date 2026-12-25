//! `caos-iroh serve` must not log what it hands out: a ticket in a log is read by
//! people and programs that were never meant to get in.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

#[test]
fn the_log_says_where_the_ticket_is_and_not_what_it_is() {
    let state = std::env::temp_dir().join(format!("caos-iroh-serve-log-{}", std::process::id()));
    std::fs::create_dir_all(&state).unwrap();
    let mut serve = Command::new(env!("CARGO_BIN_EXE_caos-iroh"))
        .args(["serve", "--port", "0", "--to", "127.0.0.1:9"])
        // Nothing answers there. The listener says so and serves all the same.
        .args(["--relay", "http://127.0.0.1:9/"])
        .arg("--state")
        .arg(&state)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = String::new();
    for line in BufReader::new(serve.stderr.take().unwrap()).lines() {
        let line = line.unwrap();
        log.push_str(&line);
        log.push('\n');
        if line.contains("ticket written to") {
            break;
        }
    }
    serve.kill().unwrap();
    serve.wait().unwrap();

    let file = state.join("ticket");
    let url = std::fs::read_to_string(&file).unwrap();
    std::fs::remove_dir_all(&state).unwrap();
    let ticket = caos_iroh::Ticket::parse(url.trim()).unwrap();
    assert!(log.contains(&file.display().to_string()), "{log}");
    assert!(!log.contains("caos://"), "{log}");
    // The id with the relay, which is logged, is as good as the ticket.
    assert!(!log.contains(&ticket.addr.id.to_string()), "{log}");
}
