#![cfg(target_os = "macos")]

//! Phase 1 of `design/macos-runner-ui.md`: `runnerd.lock`, the
//! `CAOS_MACOS_PARENT_FD=0` parent-death watcher, and the `control.sock` IPC,
//! driven through the real `runnerd --backend=macos` binary.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

const SIGTERM: i32 = 15;

/// Minimal HTTP stub: answers every `/runner/poll` with `{"idle":true}` after a
/// short delay and counts polls.
fn spawn_idle_server() -> (std::net::SocketAddr, Arc<Mutex<usize>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let polls = Arc::new(Mutex::new(0usize));
    let polls_c = Arc::clone(&polls);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let polls_c = Arc::clone(&polls_c);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    return;
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("").to_string();
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; len];
                if len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                if path == "/runner/poll" {
                    *polls_c.lock().unwrap() += 1;
                    std::thread::sleep(Duration::from_millis(100));
                }
                let _ = reader.into_inner().write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"idle\":true}",
                );
            });
        }
    });
    (addr, polls)
}

fn wait_exit(child: &mut std::process::Child, secs: u64) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if let Some(st) = child.try_wait().unwrap() {
            return Some(st);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    None
}

#[test]
fn runnerd_macos_exits_when_parent_pipe_closes_and_refuses_second_daemon() {
    let root = std::env::temp_dir().join(format!("runnerd-it-parent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let work_root = root.join("runs");
    std::fs::create_dir_all(&work_root).unwrap();
    let (addr, _polls) = spawn_idle_server();

    let base_cmd = |stdin: Stdio| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_runnerd"));
        c.arg("--backend=macos")
            .env("CAOS_SERVER_URL", format!("http://{addr}"))
            .env(
                "CAOS_HOST_PROFILES",
                "host://darwin-arm64/iphone-paired=1:preserve_home",
            )
            .env("CAOS_MACOS_WORK_ROOT", &work_root)
            .stdin(stdin)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        c
    };

    // The daemon's stdin is a pipe we hold the write end of (what CAOSRunner does).
    let mut first = base_cmd(Stdio::piped())
        .env("CAOS_MACOS_PARENT_FD", "0")
        .spawn()
        .unwrap();
    let first_stdin = first.stdin.take().unwrap();
    let lock_path = root.join("runnerd.lock");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !lock_path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(lock_path.exists(), "runnerd.lock was not created");
    std::thread::sleep(Duration::from_millis(200));

    // A second daemon on the same cache tree must be refused.
    let mut second = base_cmd(Stdio::null()).spawn().unwrap();
    let st = wait_exit(&mut second, 5).expect("second daemon must exit");
    assert!(!st.success(), "second daemon should fail, got {st}");
    let mut err = String::new();
    second
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert!(err.contains("already holds"), "{err}");
    assert!(
        first.try_wait().unwrap().is_none(),
        "first daemon must keep running"
    );

    // Parent death: closing the write end makes read(0) hit EOF -> clean exit.
    drop(first_stdin);
    let st = wait_exit(&mut first, 10).expect("daemon must exit after parent pipe EOF");
    assert!(st.success(), "expected exit 0, got {st}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn runnerd_macos_control_socket_pauses_polling_and_resumes() {
    let root = std::env::temp_dir().join(format!("runnerd-it-ctl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let work_root = root.join("runs");
    std::fs::create_dir_all(&work_root).unwrap();
    // `sockaddr_un` paths are capped near 104 bytes on macOS and `$TMPDIR` is
    // long, so the socket lives under a short /tmp directory of its own.
    let sock_dir = std::path::PathBuf::from(format!("/tmp/rdc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&sock_dir);
    let sock = sock_dir.join("c.sock");
    let (addr, polls) = spawn_idle_server();

    let mut runnerd = Command::new(env!("CARGO_BIN_EXE_runnerd"))
        .arg("--backend=macos")
        .env("CAOS_SERVER_URL", format!("http://{addr}"))
        .env(
            "CAOS_HOST_PROFILES",
            "host://darwin-arm64/iphone-paired=1:preserve_home",
        )
        .env("CAOS_MACOS_WORK_ROOT", &work_root)
        .env("CAOS_MACOS_CONTROL_SOCKET", &sock)
        .env("CAOS_MACOS_PAUSED_PROFILES", "iphone-paired")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let call = |req: &str| -> serde_json::Value {
        let mut s = std::os::unix::net::UnixStream::connect(&sock).unwrap();
        s.write_all(format!("{req}\n").as_bytes()).unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "control.sock was not bound");
    assert_eq!(
        std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Started paused via CAOS_MACOS_PAUSED_PROFILES: no polls leak out.
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(*polls.lock().unwrap(), 0, "paused profile must not poll");
    let snap = call(r#"{"cmd":"snapshot"}"#);
    assert_eq!(snap["profiles"][0]["paused"], true);
    assert_eq!(snap["pid"], runnerd.id());

    assert_eq!(
        call(r#"{"cmd":"set_pause","profile":"iphone-paired","paused":false}"#)["ok"],
        true
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while *polls.lock().unwrap() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        *polls.lock().unwrap() > 0,
        "resume must start polling promptly"
    );

    assert_eq!(unsafe { kill(runnerd.id() as i32, SIGTERM) }, 0);
    let st = wait_exit(&mut runnerd, 10).expect("exit on SIGTERM");
    assert!(st.success(), "{st}");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&sock_dir);
}
