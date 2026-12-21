//! `caos-iroh listen` as a process: the ticket comes from a file, never argv,
//! and the bound URL is read back from `--url-file`. No relay or network: the
//! bridge dials the ticket only on the first request, and none is made.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Kill(Child);
impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn listen_binds_port_zero_and_writes_url_file() {
    let dir = tempfile::tempdir().unwrap();
    let ticket = caos_iroh::Ticket::for_secret_bytes(&[7u8; 32]).to_url();
    let ticket_file = dir.path().join("ticket");
    // Surrounding whitespace, as a file written with `echo` would have.
    std::fs::write(&ticket_file, format!("  {ticket}\n")).unwrap();
    std::fs::set_permissions(&ticket_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let url_file = dir.path().join("sub").join("url");

    let child = Command::new(env!("CARGO_BIN_EXE_caos-iroh"))
        .args(["listen", "--ticket-file"])
        .arg(&ticket_file)
        .args(["--bind", "127.0.0.1:0", "--url-file"])
        .arg(&url_file)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn caos-iroh");
    let mut child = Kill(child);

    let deadline = Instant::now() + Duration::from_secs(30);
    let url = loop {
        if let Ok(text) = std::fs::read_to_string(&url_file) {
            if text.ends_with('\n') {
                break text.trim().to_string();
            }
        }
        if let Some(status) = child.0.try_wait().unwrap() {
            let mut err = String::new();
            child
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            panic!("caos-iroh exited early ({status}): {err}");
        }
        assert!(Instant::now() < deadline, "no url file after 30s");
        std::thread::sleep(Duration::from_millis(50));
    };

    let hostport = url.strip_prefix("http://").expect("an http:// URL");
    let addr: std::net::SocketAddr = hostport.parse().expect("host:port");
    assert!(addr.ip().is_loopback());
    assert_ne!(addr.port(), 0, "the REAL bound port is written, not :0");
    // It is really listening there.
    std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect to bridge");
    // 0600, like the ticket file.
    let mode = std::fs::metadata(&url_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    // The ticket is not in the process's argv.
    #[cfg(target_os = "linux")]
    {
        let cmdline = std::fs::read(format!("/proc/{}/cmdline", child.0.id())).unwrap();
        assert!(!String::from_utf8_lossy(&cmdline).contains(&ticket));
    }
}

#[test]
fn listen_without_a_ticket_fails_with_usage() {
    let out = Command::new(env!("CARGO_BIN_EXE_caos-iroh"))
        .args(["listen", "--bind", "127.0.0.1:0"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("listen needs a ticket"));
}
