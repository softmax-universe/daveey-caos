//! `caos runner` with a resident worker: after `SIGUSR1` it ends, although nobody needs
//! its slot, and gives the instance back to the server first.
//!
//! And with an ordinary one: it stops a job that the server has given up.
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
/// Set for a worker that never ends: the file that it writes first.
const STARTED: &str = "LEAVE_TEST_STARTED";

extern "C" {
    fn getuid() -> u32;
    fn getgid() -> u32;
    fn kill(pid: i32, signal: i32) -> i32;
}

fn main() {
    if let Some(file) = std::env::var_os(STARTED) {
        std::fs::write(file, "").unwrap();
        std::thread::sleep(Duration::from_secs(600));
    } else if let Some(caos) = std::env::var_os(CAOS) {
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
        a_job_stops_when_the_server_has_given_it_up();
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

/// The path and the body of what a runner asked.
type Asks = mpsc::Receiver<(String, serde_json::Value)>;

/// A server with one job, whose `ArgTree` it returns. It passes on what it is asked,
/// but for the objects. A job's renewal is refused once `gone` is there.
fn serve(gone: std::path::PathBuf) -> (String, String, Asks) {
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
            let mut status = "200 OK";
            let reply = match objects.get(&path) {
                Some(object) => object.clone(),
                None => {
                    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    if body.get("nonce").is_some() && gone.exists() {
                        status = "410 Gone";
                    }
                    let _ = asked.send((path, body));
                    br#"{"idle":true}"#.to_vec()
                }
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                reply.len()
            );
            // One that has been killed meanwhile does not wait for its answer.
            let _ = stream
                .get_mut()
                .write_all(&[head.as_bytes(), &reply].concat());
        }
    });
    (url, arg_tree.to_string(), asks)
}

/// Start a runner with `job`, and this program with `worker` in its environment as the
/// worker.
fn start(
    dir: &std::path::Path,
    url: &str,
    job: serde_json::Value,
    worker: &[(&str, &str)],
) -> Runner {
    let mut runner = Runner(
        Command::new(env!("CARGO_BIN_EXE_caos"))
            .args(["runner", "--job=-"])
            .stdin(Stdio::piped())
            .env("CAOS_SERVER_URL", url)
            // Neither is the machine's own, so the runner cleans up nothing else.
            .env("CAOS_CAS_DIR", dir.join("cas"))
            .env("CAOS_SECRET_DIR", dir.join("secret"))
            .env("CAOS_NEXT_SOCKET", dir.join("next.sock"))
            .env("CAOS_WORKER_BIN", std::env::current_exe().unwrap())
            .env("CAOS_WORKER_UID", unsafe { getuid() }.to_string())
            .env("CAOS_WORKER_GID", unsafe { getgid() }.to_string())
            .env("CAOS_LEASE_RENEW_MS", "200")
            .envs(worker.iter().copied())
            .spawn()
            .unwrap(),
    );
    let mut stdin = runner.0.stdin.take().unwrap();
    stdin.write_all(job.to_string().as_bytes()).unwrap();
    runner
}

const WAIT: Duration = Duration::from_secs(20);

fn ended(runner: &mut Runner) -> std::process::ExitStatus {
    let started = Instant::now();
    loop {
        if let Some(status) = runner.0.try_wait().unwrap() {
            return status;
        }
        assert!(started.elapsed() < WAIT, "it did not end");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn a_resident_worker_ends_when_its_host_leaves() {
    let dir = std::env::temp_dir().join(format!("caos-leave-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (url, arg_tree, asks) = serve(dir.join("gone"));
    let job = serde_json::json!({ "req": arg_tree, "nonce": "b", "tenure": "c" });
    let caos = env!("CARGO_BIN_EXE_caos");
    let mut runner = start(&dir, &url, job, &[("CAOS_RESIDENT", "1"), (CAOS, caos)]);

    // The second one says that it stays although there is no job.
    for _ in 0..2 {
        while asks.recv_timeout(WAIT).expect("a poll").0 != "/runner/poll" {}
    }
    assert_eq!(
        unsafe { kill(i32::try_from(runner.0.id()).unwrap(), SIGUSR1) },
        0
    );
    let status = ended(&mut runner);
    assert!(status.success(), "{status}");
    assert!(
        asks.try_iter()
            .any(|(path, body)| path == "/runner/lease" && body["release"] == true),
        "it did not give the instance back"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

fn a_job_stops_when_the_server_has_given_it_up() {
    let dir = std::env::temp_dir().join(format!("caos-gone-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (url, arg_tree, asks) = serve(dir.join("gone"));
    let job = serde_json::json!({ "req": arg_tree, "nonce": "b", "renew": true });
    let begun = dir.join("begun");
    let mut runner = start(&dir, &url, job, &[(STARTED, begun.to_str().unwrap())]);

    let (path, body) = asks.recv_timeout(WAIT).expect("a first word");
    assert_eq!(
        (path.as_str(), &body["nonce"]),
        ("/runner/lease", &"b".into())
    );
    let started = Instant::now();
    while !begun.exists() {
        assert!(started.elapsed() < WAIT, "the worker did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(runner.0.try_wait().unwrap().is_none());
    std::fs::write(dir.join("gone"), "").unwrap();
    let status = ended(&mut runner);
    assert!(status.success(), "{status}");
    std::fs::remove_dir_all(&dir).unwrap();
}
