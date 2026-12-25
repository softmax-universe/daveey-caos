//! `SIGUSR1`: runnerd takes no more jobs, finishes the one it has, and exits 0.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[test]
fn a_draining_runner_finishes_its_job_and_takes_no_other() {
    let dir = std::env::temp_dir().join(format!("runnerd-drain-{}", std::process::id()));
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

    let mut runnerd = Command::new(env!("CARGO_BIN_EXE_runnerd"))
        .env("CAOS_SERVER_URL", &url)
        .env("CAOS_DOCKER_BIN", &docker)
        .env("CAOS_RUNNER_SLOTS", "1")
        .env_remove("CAOS_RUNNER_BACKEND")
        .spawn()
        .unwrap();
    polls.recv_timeout(Duration::from_secs(10)).unwrap();
    let pid = runnerd.id().to_string();
    assert!(Command::new("kill")
        .args(["-USR1", &pid])
        .status()
        .unwrap()
        .success());

    let started = Instant::now();
    let status = loop {
        if let Some(status) = runnerd.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(20) {
            runnerd.kill().unwrap();
            panic!("runnerd did not exit");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
    let runs = std::fs::read_to_string(&finished).expect("the job was not finished");
    assert_eq!(runs.lines().count(), 1);
    assert!(polls.try_recv().is_err(), "it asked for another job");
    let _ = std::fs::remove_dir_all(&dir);
}
