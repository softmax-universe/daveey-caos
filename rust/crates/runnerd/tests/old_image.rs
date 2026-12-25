//! Images whose `/bin/caos` is from before `runner --job=-` (2026-12-25).
//!
//! The first test is its own `docker`, which is why this program has a `main` of its
//! own: the image that the suite tests in has no shell. The second runs a real
//! container and needs an image with such a `caos`; its comment says how to make one.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha1::{Digest, Sha1};

const SECRET: &str = "s3cret-value";
const TOKEN: &str = "t0ken-value";

/// Set for the `docker` of a runner: the folder where it notes its calls.
const DOCKER_NOTES: &str = "OLD_IMAGE_TEST_DOCKER";

fn main() {
    if let Some(notes) = std::env::var_os(DOCKER_NOTES) {
        docker(Path::new(&notes));
    } else if cfg!(target_os = "linux") {
        a_job_for_an_old_image_gets_our_runner_and_stays_out_of_every_argument();
        a_job_starts_only_once_the_server_heard_that_it_arrived();
        a_job_ends_when_the_server_no_longer_answers();
        match std::env::var("CAOS_TEST_OLD_IMAGE") {
            Ok(base) => a_real_old_image_runs_its_job(&base),
            Err(_) => println!("CAOS_TEST_OLD_IMAGE is not set: no test with a real container"),
        }
    }
}

/// As much of a caos server as a runner needs.
#[derive(Default)]
struct Served {
    objects: HashMap<String, Vec<u8>>,
    jobs: Vec<Value>,
    results: Vec<Value>,
    /// The nonces of `/runner/lease`, and those that it refuses.
    renewed: Vec<String>,
    gone: Vec<String>,
    /// Nobody gets an answer any more.
    silent: bool,
}

struct Server {
    url: String,
    served: Arc<Mutex<Served>>,
}

impl Server {
    fn start() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = Arc::new(Mutex::new(Served::default()));
        let shared = served.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let shared = shared.clone();
                std::thread::spawn(move || answer(stream.unwrap(), &shared));
            }
        });
        Server { url, served }
    }

    fn put(&self, kind: &str, content: &[u8]) -> String {
        store(&mut self.served.lock().unwrap(), &serialized(kind, content))
    }

    fn give(&self, image_ref: &str, req: &str, nonce: &str) {
        self.served.lock().unwrap().jobs.push(json!({
            "req": req, "nonce": nonce, "image_ref": image_ref,
            "token": TOKEN, "secrets": {"key": SECRET},
        }));
    }
}

fn serialized(kind: &str, content: &[u8]) -> Vec<u8> {
    let mut raw = format!("{kind} {}\0", content.len()).into_bytes();
    raw.extend(content);
    raw
}

fn store(served: &mut Served, raw: &[u8]) -> String {
    let hash: String = Sha1::digest(raw)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    served.objects.insert(hash.clone(), raw.to_vec());
    hash
}

fn answer(stream: std::net::TcpStream, served: &Mutex<Served>) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut words = line.split(' ');
    let (method, path) = (words.next().unwrap(), words.next().unwrap());
    let mut length = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let header = header.trim().to_ascii_lowercase();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();

    if served.lock().unwrap().silent {
        return;
    }
    let mut gone = false;
    let found = match (method, path) {
        ("POST", "/runner/poll") => {
            let job = {
                let jobs = &mut served.lock().unwrap().jobs;
                (!jobs.is_empty()).then(|| jobs.remove(0))
            };
            Some(match job {
                Some(job) => json!({ "job": job }).to_string().into_bytes(),
                None => {
                    std::thread::sleep(Duration::from_millis(100));
                    br#"{"idle":true}"#.to_vec()
                }
            })
        }
        ("POST", "/runner/result") => {
            let result = serde_json::from_slice(&body).unwrap();
            served.lock().unwrap().results.push(result);
            Some(Vec::new())
        }
        ("POST", "/runner/lease") => {
            let body: Value = serde_json::from_slice(&body).unwrap();
            let nonce = body["nonce"].as_str().unwrap().to_string();
            let mut served = served.lock().unwrap();
            gone = served.gone.contains(&nonce);
            served.renewed.push(nonce);
            Some(Vec::new())
        }
        ("POST", "/object/") => Some(store(&mut served.lock().unwrap(), &body).into_bytes()),
        _ => {
            let hash = path.strip_prefix("/object/").unwrap_or_default();
            served.lock().unwrap().objects.get(hash).cloned()
        }
    };
    let status = if gone {
        "410 Gone"
    } else if found.is_some() {
        "200 OK"
    } else {
        "404 Not Found"
    };
    let content = found.unwrap_or_default();
    let mut stream = reader.into_inner();
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        content.len()
    );
    let _ = stream.write_all(head.as_bytes());
    if method != "HEAD" {
        let _ = stream.write_all(&content);
    }
}

struct Runnerd(Child);

impl Runnerd {
    fn command(server: &Server, docker: &str, network: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_runnerd"));
        command
            .env("CAOS_SERVER_URL", &server.url)
            .env("CAOS_RUNNER_SLOTS", "1")
            .env("CAOS_DOCKER_BIN", docker)
            .env("CAOS_DOCKER_NETWORK", network)
            .env_remove("CAOS_DOCKER_ARGS")
            .env_remove("CAOS_RUNNER_BACKEND")
            .env_remove("CAOS_RUNNER_REQUIRE")
            .env_remove("CAOS_RUNNER_SOCKET")
            .env_remove("CAOS_RUNNER_TOKEN")
            .env_remove("CAOS_RUNNER_TOKEN_FILE");
        command
    }
}

impl Drop for Runnerd {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A docker that notes its calls. What it says to `run` is what `caos` of
/// 01e8129b (2026-12-22) says to `runner --job=-`.
fn docker(notes: &Path) {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let note = |name: &str, mut from: &mut dyn Read| {
        let mut file = std::fs::File::options()
            .create(true)
            .append(true)
            .open(notes.join(name))
            .unwrap();
        std::io::copy(&mut from, &mut file).unwrap();
        file.write_all(b"\n").unwrap();
    };
    note("calls", &mut args.join(" ").as_bytes());
    match args[0].as_str() {
        "run" if notes.join("endless").exists() => {
            std::fs::write(notes.join("runs"), "").unwrap();
            until("it is removed", || notes.join("removed").exists());
            std::process::exit(137);
        }
        "rm" => std::fs::write(notes.join("removed"), "").unwrap(),
        "run" => {
            eprintln!("caos: invalid job json: EOF while parsing a value at line 1 column 1");
            std::process::exit(1);
        }
        "cp" => {
            std::fs::copy(&args[1], notes.join("copied")).unwrap();
        }
        "start" => note("stdin", &mut std::io::stdin()),
        _ => {}
    }
}

fn a_job_for_an_old_image_gets_our_runner_and_stays_out_of_every_argument() {
    let dir: PathBuf = std::env::temp_dir().join(format!("runnerd-old-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let server = Server::start();
    server.give("old@sha256:1", "aaaa", "first");
    server.give("old@sha256:1", "bbbb", "second");
    let itself = std::env::current_exe().unwrap();
    let mut command = Runnerd::command(&server, itself.to_str().unwrap(), "none");
    let runnerd = Runnerd(command.env(DOCKER_NOTES, &dir).spawn().unwrap());
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    until("both containers were removed", || {
        read("calls").matches("rm -f caos-worker-second").count() == 1
    });
    drop(runnerd);

    let calls = read("calls");
    let verbs: Vec<&str> = calls
        .lines()
        .filter_map(|line| line.split(' ').next())
        .filter(|verb| !["image", "pull", "ps"].contains(verb))
        .collect();
    // The second job does not try the image's own runner again.
    let ours = ["create", "cp", "start", "rm"];
    assert_eq!(
        verbs,
        [&["run", "rm"][..], &ours, &ours].concat(),
        "{calls}"
    );
    for hidden in [SECRET, TOKEN] {
        assert!(!calls.contains(hidden), "{calls}");
    }
    let jobs: Vec<Value> = read("stdin")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(jobs.len(), 2);
    assert_eq!(
        (&jobs[0]["nonce"], &jobs[1]["nonce"]),
        (&json!("first"), &json!("second"))
    );
    assert_eq!(jobs[0]["secrets"]["key"], SECRET);
    let this = std::fs::read(env!("CARGO_BIN_EXE_runnerd")).unwrap();
    assert!(std::fs::read(dir.join("copied")).unwrap() == this);
    // Neither the refused start nor anything after it is a failed job.
    assert_eq!(server.served.lock().unwrap().results, Vec::<Value>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The server offers a job again when it hears nothing from the runner that got it.
/// So a runner that comes too late must not start it.
fn a_job_starts_only_once_the_server_heard_that_it_arrived() {
    let dir: PathBuf = std::env::temp_dir().join(format!("runnerd-late-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let server = Server::start();
    for nonce in ["late", "ours"] {
        server.give("image@sha256:1", "aaaa", nonce);
    }
    {
        let mut served = server.served.lock().unwrap();
        served.gone.push("late".to_string());
        for job in &mut served.jobs {
            job["renew"] = json!(true);
        }
    }
    let itself = std::env::current_exe().unwrap();
    let mut command = Runnerd::command(&server, itself.to_str().unwrap(), "none");
    let runnerd = Runnerd(command.env(DOCKER_NOTES, &dir).spawn().unwrap());
    let calls = || std::fs::read_to_string(dir.join("calls")).unwrap_or_default();
    until("the second job ran", || {
        calls().contains("rm -f caos-worker-ours")
    });
    drop(runnerd);
    assert!(!calls().contains("late"), "{}", calls());
    let served = server.served.lock().unwrap();
    assert_eq!(served.renewed[..2], ["late", "ours"]);
    assert_eq!(served.results, Vec::<Value>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The server gives up a job that it no longer hears of. So the job must be over when
/// the caller tries again, also in an image whose `caos` does not know that.
fn a_job_ends_when_the_server_no_longer_answers() {
    let dir: PathBuf = std::env::temp_dir().join(format!("runnerd-cut-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("endless"), "").unwrap();
    let server = Server::start();
    server.give("image@sha256:1", "aaaa", "job");
    server.served.lock().unwrap().jobs[0]["renew"] = json!(true);
    let itself = std::env::current_exe().unwrap();
    let mut command = Runnerd::command(&server, itself.to_str().unwrap(), "none");
    command
        .env(DOCKER_NOTES, &dir)
        .env("CAOS_JOB_ALONE_SECS", "8");
    let runnerd = Runnerd(command.spawn().unwrap());
    until("the job runs", || dir.join("runs").exists());
    until("a second word", || {
        server.served.lock().unwrap().renewed.len() > 2
    });
    assert!(!dir.join("removed").exists());
    server.served.lock().unwrap().silent = true;
    until("the job was stopped", || dir.join("removed").exists());
    drop(runnerd);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A real container, whose `caos` is from 01e8129b. In a checkout of that commit:
///
/// ```text
/// RUSTFLAGS="-C target-feature=+crt-static" cargo build --release -p caos \
///     --target x86_64-unknown-linux-gnu
/// printf 'FROM busybox:musl\nCOPY --chmod=4755 caos /bin/caos\n' > Dockerfile
/// docker build -t caos-old .
/// ```
///
/// Then, here, with the same RUSTFLAGS and target, because the runner that is
/// copied in must be static:
///
/// ```text
/// CAOS_TEST_OLD_IMAGE=caos-old cargo test -p runnerd --test old_image
/// ```
fn a_real_old_image_runs_its_job(base: &str) {
    let dir: PathBuf = std::env::temp_dir().join(format!("runnerd-real-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // The worker uses the image's own caos for its input and its result.
    let worker = "#!/bin/sh\nset -e\ncaos get /cas/args/in\nsecret=$(cat /secret/key)\n\
         echo \"$(cat /cas/args/in) ${#secret} $(id -u)\" > /tmp/out\n\
         tr '\\0' ' ' < /proc/1/cmdline >> /tmp/out\ncaos put /tmp/out /cas/out\n";
    std::fs::write(dir.join("worker"), worker).unwrap();
    let dockerfile = format!("FROM {base}\nCOPY --chmod=755 worker /worker\n");
    std::fs::write(dir.join("Dockerfile"), dockerfile).unwrap();
    let image = "caos-old-image-test";
    let built = Command::new("docker")
        .args(["build", "-q", "-t", image, dir.to_str().unwrap()])
        .status();
    assert!(built.unwrap().success());

    let server = Server::start();
    let entry = |name: &str, content: &str| {
        let hash = server.put("blob", content.as_bytes());
        let raw = (0..40).step_by(2);
        let mut entry = format!("100644 {name}\0").into_bytes();
        entry.extend(raw.map(|i| u8::from_str_radix(&hash[i..i + 2], 16).unwrap()));
        entry
    };
    let jobs = ["one", "two"].map(|input| {
        let tree = [entry("base", image), entry("in", input)].concat();
        (server.put("tree", &tree), input)
    });
    let _runnerd = Runnerd(Runnerd::command(&server, "docker", "host").spawn().unwrap());
    for (n, (req, input)) in jobs.iter().enumerate() {
        server.give(image, req, &format!("old-{}-{input}", std::process::id()));
        until(input, || server.served.lock().unwrap().results.len() > n);
        let served = server.served.lock().unwrap();
        let result = &served.results[n];
        assert_eq!(result["ok"], true, "{result}");
        let hash = result["result"]
            .as_str()
            .unwrap()
            .rsplit(' ')
            .next()
            .unwrap();
        let output = String::from_utf8(served.objects[hash].clone()).unwrap();
        let (_, output) = output.split_once('\0').unwrap();
        let runner = "/caos-container-runner container-runner ";
        assert_eq!(output, format!("{input} {} 1000\n{runner}", SECRET.len()));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
