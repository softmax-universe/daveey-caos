//! `SIGUSR1`: runnerd takes no more jobs, finishes the one it has, and exits 0.
//! `SIGUSR2` before that: it goes on taking jobs. It passes `SIGUSR1` on to its
//! containers, because one with a resident worker ends only when it is told to.
//!
//! No `kill`, `sleep` or shell here: the image that the suite tests in has none. This
//! program is runnerd's `docker` itself, which is why it has a `main` of its own.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const SIGUSR1: std::ffi::c_int = 10;
const SIGUSR2: std::ffi::c_int = 12;
/// Set for the `docker` of a runner: the file that gets a line for each finished job.
const FINISHED: &str = "DRAIN_TEST_FINISHED";
/// Set as well if the container has a resident worker: the file that is there once it
/// has been told to end.
const TOLD: &str = "DRAIN_TEST_TOLD";

fn main() {
    if let Some(finished) = std::env::var_os(FINISHED) {
        let told = std::env::var_os(TOLD).map(PathBuf::from);
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args[0] == "ps" && args.iter().any(|arg| arg == "status=running") {
            println!("one\ntwo");
        } else if let (Some(told), "kill") = (&told, args[0].as_str()) {
            assert_eq!(args[1..], ["--signal", "USR1", "one", "two"]);
            std::fs::write(told, "").unwrap();
        } else if args[0] == "run" {
            // The job is a container that takes two seconds.
            std::thread::sleep(Duration::from_secs(2));
            while told.as_ref().is_some_and(|told| !told.exists()) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let mut file = std::fs::File::options()
                .create(true)
                .append(true)
                .open(finished)
                .unwrap();
            writeln!(file, "done").unwrap();
        }
    } else if cfg!(target_os = "linux") {
        a_draining_runner_finishes_its_job_and_takes_no_other(false);
        a_draining_runner_finishes_its_job_and_takes_no_other(true);
        a_runner_that_need_not_drain_after_all_takes_jobs_again();
    }
}

/// A runner with one slot, on a server that has a job for every poll. It ends with the
/// test, also with one that fails: whoever reads the test's output waits for it.
struct Runner {
    dir: PathBuf,
    process: Child,
    /// Hears of each poll.
    polls: mpsc::Receiver<()>,
}

fn start(name: &str, resident: bool) -> Runner {
    let dir = std::env::temp_dir().join(format!("runnerd-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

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
            if polled.send(()).is_err() {
                return;
            }
        }
    });

    let told = resident.then(|| (TOLD, dir.join("told")));
    let process = Command::new(env!("CARGO_BIN_EXE_runnerd"))
        .envs(told)
        .env("CAOS_SERVER_URL", &url)
        .env("CAOS_DOCKER_BIN", std::env::current_exe().unwrap())
        .env(FINISHED, dir.join("finished"))
        .env("CAOS_RUNNER_SLOTS", "1")
        .env_remove("CAOS_RUNNER_BACKEND")
        .spawn()
        .unwrap();
    let runner = Runner {
        dir,
        process,
        polls,
    };
    runner.polls.recv_timeout(Duration::from_secs(10)).unwrap();
    runner
}

impl Runner {
    fn signal(&self, signal: std::ffi::c_int) {
        extern "C" {
            fn kill(pid: i32, signal: std::ffi::c_int) -> std::ffi::c_int;
        }
        let pid = i32::try_from(self.process.id()).unwrap();
        assert_eq!(unsafe { kill(pid, signal) }, 0);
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

fn a_draining_runner_finishes_its_job_and_takes_no_other(resident: bool) {
    let mut runner = start("drain", resident);
    runner.signal(SIGUSR1);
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

fn a_runner_that_need_not_drain_after_all_takes_jobs_again() {
    let runner = start("resume", false);
    runner.signal(SIGUSR1);
    // Two signals that arrive together are handled in no useful order.
    std::thread::sleep(Duration::from_millis(500));
    runner.signal(SIGUSR2);
    let next = runner.polls.recv_timeout(Duration::from_secs(20));
    assert!(next.is_ok(), "it asked for no other job");
    assert_eq!(runner.jobs_done(), 1);
}
