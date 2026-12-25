//! `caos runner` with a resident worker: after `SIGUSR1` it ends, although nobody needs
//! its slot, and gives the instance back to the server first.
//!
//! This program is the worker itself, because the image that the suite tests in has no
//! shell. That is why it has a `main` of its own.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gix::objs::Kind;

const SIGUSR1: i32 = 10;
/// Set for the worker: the `caos` that it asks for its next job.
const CAOS: &str = "LEAVE_TEST_CAOS";

extern "C" {
    fn getuid() -> u32;
    fn getgid() -> u32;
    fn kill(pid: i32, signal: i32) -> i32;
}

fn main() {
    if let Some(caos) = std::env::var_os(CAOS) {
        // Its runner waits for the signal, which must not keep it from the worker's
        // own programs.
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let blocked = status
            .lines()
            .find_map(|line| line.strip_prefix("SigBlk:"))
            .unwrap();
        let blocked = u64::from_str_radix(blocked.trim(), 16).unwrap();
        assert_eq!(blocked & (1 << (SIGUSR1 - 1)), 0, "SIGUSR1 is blocked");
        // Done with its job, whose outcome does not matter here.
        let next = Command::new(caos)
            .args(["next", "--error", "none"])
            .status();
        assert!(!next.unwrap().success(), "there is no next job");
    } else if cfg!(target_os = "linux") {
        a_resident_worker_ends_when_its_host_leaves();
    }
}

/// Ends with the test, also with one that fails.
struct Runner(Child);

impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn a_resident_worker_ends_when_its_host_leaves() {
    let mut objects = HashMap::new();
    let mut object = |kind: Kind, content: &[u8]| {
        let oid = gix::objs::compute_hash(gix::hash::Kind::Sha1, kind, content).unwrap();
        let mut bytes = format!("{kind} {}\0", content.len()).into_bytes();
        bytes.extend_from_slice(content);
        objects.insert(format!("/object/{oid}"), bytes);
        oid
    };
    let mut tree = Vec::new();
    for name in ["affinity", "base"] {
        let blob = object(Kind::Blob, name.as_bytes());
        tree.extend_from_slice(format!("100644 {name}\0").as_bytes());
        tree.extend_from_slice(blob.as_bytes());
    }
    let arg_tree = object(Kind::Tree, &tree);

    // A server without another job. It passes on what it is asked, but for the objects.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (asked, asks) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            let (mut request, mut line, mut length) = (String::new(), String::new(), 0);
            stream.read_line(&mut request).unwrap();
            while stream.read_line(&mut line).unwrap() > 2 {
                let header = line.to_ascii_lowercase();
                if let Some(value) = header.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            let path = request.split(' ').nth(1).unwrap().to_string();
            let reply = match objects.get(&path) {
                Some(object) => object.clone(),
                None => {
                    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let _ = asked.send((path, body));
                    br#"{"idle":true}"#.to_vec()
                }
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                reply.len()
            );
            // One that has been killed meanwhile does not wait for its answer.
            let _ = stream
                .get_mut()
                .write_all(&[head.as_bytes(), &reply].concat());
        }
    });

    let dir = std::env::temp_dir().join(format!("caos-leave-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let caos = env!("CARGO_BIN_EXE_caos");
    let mut runner = Runner(
        Command::new(caos)
            .args(["runner", "--job=-"])
            .stdin(Stdio::piped())
            .env("CAOS_SERVER_URL", &url)
            // Neither is the machine's own, so the runner cleans up nothing else.
            .env("CAOS_CAS_DIR", dir.join("cas"))
            .env("CAOS_SECRET_DIR", dir.join("secret"))
            .env("CAOS_NEXT_SOCKET", dir.join("next.sock"))
            .env("CAOS_WORKER_BIN", std::env::current_exe().unwrap())
            .env("CAOS_WORKER_UID", unsafe { getuid() }.to_string())
            .env("CAOS_WORKER_GID", unsafe { getgid() }.to_string())
            .env("CAOS_RESIDENT", "1")
            .env(CAOS, caos)
            .spawn()
            .unwrap(),
    );
    let job = serde_json::json!({ "req": arg_tree.to_string(), "nonce": "b", "tenure": "c" });
    let mut stdin = runner.0.stdin.take().unwrap();
    stdin.write_all(job.to_string().as_bytes()).unwrap();
    drop(stdin);

    let wait = Duration::from_secs(20);
    // The second one says that it stays although there is no job.
    for _ in 0..2 {
        while asks.recv_timeout(wait).expect("a poll").0 != "/runner/poll" {}
    }
    assert_eq!(
        unsafe { kill(i32::try_from(runner.0.id()).unwrap(), SIGUSR1) },
        0
    );
    let started = Instant::now();
    let status = loop {
        if let Some(status) = runner.0.try_wait().unwrap() {
            break status;
        }
        assert!(started.elapsed() < wait, "it did not end");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
    assert!(
        asks.try_iter()
            .any(|(path, body)| path == "/runner/lease" && body["release"] == true),
        "it did not give the instance back"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
