//! `SIGUSR1`: runnerd takes no more jobs, finishes the one it has, and exits 0.
//! `SIGUSR2` before that: it goes on taking jobs.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A runner with one slot, on a server that has a job for every poll.
struct Runner {
    dir: PathBuf,
    process: Child,
    /// Hears of each poll.
    polls: mpsc::Receiver<()>,
}

fn start(name: &str) -> Runner {
    let dir = std::env::temp_dir().join(format!("runnerd-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (docker, finished) = (dir.join("docker"), dir.join("finished"));
    // The job is a container that takes two seconds.
    let script = format!(
        "#!/bin/sh\ncase \"$1\" in run) sleep 2; echo done >> {} ;; esac\n",
        finished.display()
    );
    std::fs::write(&docker, script).unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Answers every poll with a job at once, and says that it did.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (polled, polls) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            let (mut line, mut length) = (String::new(), 0);
            while stream.read_line(&mut line).unwrap() > 2 {
                let header = line.to_ascii_lowercase();
                if let Some(value) = header.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            stream.read_exact(&mut vec![0; length]).unwrap();
            let body = r#"{"job":{"req":"a","nonce":"b","image_ref":"c"}}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.get_mut().write_all(reply.as_bytes()).unwrap();
            polled.send(()).unwrap();
        }
    });

    let process = Command::new(env!("CARGO_BIN_EXE_runnerd"))
        .env("CAOS_SERVER_URL", &url)
        .env("CAOS_DOCKER_BIN", &docker)
        .env("CAOS_RUNNER_SLOTS", "1")
        .env_remove("CAOS_RUNNER_BACKEND")
        .spawn()
        .unwrap();
    polls.recv_timeout(Duration::from_secs(10)).unwrap();
    Runner {
        dir,
        process,
        polls,
    }
}

impl Runner {
    fn signal(&self, signal: &str) {
        let pid = self.process.id().to_string();
        let sent = Command::new("kill").args([signal, &pid]).status().unwrap();
        assert!(sent.success());
    }

    fn jobs_done(&self) -> usize {
        std::fs::read_to_string(self.dir.join("finished")).map_or(0, |runs| runs.lines().count())
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_draining_runner_finishes_its_job_and_takes_no_other() {
    let mut runner = start("drain");
    runner.signal("-USR1");
    let started = Instant::now();
    let status = loop {
        if let Some(status) = runner.process.try_wait().unwrap() {
            break status;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "it did not exit"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
    assert_eq!(runner.jobs_done(), 1);
    assert!(runner.polls.try_recv().is_err(), "it asked for another job");
}

#[test]
fn a_runner_that_need_not_drain_after_all_takes_jobs_again() {
    let runner = start("resume");
    runner.signal("-USR1");
    runner.signal("-USR2");
    let next = runner.polls.recv_timeout(Duration::from_secs(20));
    assert!(next.is_ok(), "it asked for no other job");
    assert_eq!(runner.jobs_done(), 1);
}
