//! Redis faults on the way to a result (ENGINEERING.md, "Optional work stays off
//! liveness paths"): the writes that fail, the writes that never return, and a
//! redis whose address swallows connections.
use super::native_identity_tests::{digest, Fault, Faults, Fixture};
use super::*;
use std::io::Read;

fn trace_write(args: &[String]) -> bool {
    args[0] == "RPUSH" && args[1].starts_with("caos:trace:")
}

fn result_write(args: &[String]) -> bool {
    args[0] == "SET" && args[1].starts_with("caos:result:")
}

/// Run one job to its result, and say how long the caller waited.
fn deliver(faults: Faults) -> (Fixture, Duration) {
    let fixture = Fixture::with_faults(faults);
    let image = digest('a');
    let worker = fixture.worker(Some(image.clone()), None);
    fixture.ready(&image);
    let began = Instant::now();
    let answer = fixture.call().unwrap();
    let waited = began.elapsed();
    worker.join().unwrap();
    assert!(answer.body.starts_with(b"blob "));
    (fixture, waited)
}

#[test]
fn redis_liveness_trace_events_are_all_written_in_order() {
    let (fixture, _) = deliver(|_| None);
    let (bound, _) = bind_native_request(
        &fixture.config,
        &fixture.request,
        "unforged@sha256:756e666f726765643a63616f732d72756e6e65723a76312e3100000000000000",
    )
    .unwrap()
    .unwrap();
    let kinds: Vec<String> = crate::status::read(&fixture.config, &bound)
        .events
        .into_iter()
        .map(|event| event.kind)
        .collect();
    assert_eq!(kinds, ["requested", "started", "ended"]);
}

#[test]
fn redis_liveness_result_is_delivered_when_writes_fail() {
    deliver(|args| (trace_write(args) || result_write(args)).then_some(Fault::Fails));
}

/// The cache's failures are logged on the request's own threads, so a log line
/// that cannot be written must not fail the request.
#[cfg(target_os = "linux")]
#[test]
fn redis_liveness_result_is_delivered_when_stderr_is_unwritable_too() {
    let test = "redis_liveness_result_is_delivered_when_stderr_is_unwritable_too";
    crate::unwritable_stderr::run(module_path!(), test, || {
        deliver(|args| {
            (matches!(args[0].as_str(), "GET" | "SET") && args[1].starts_with("caos:result:"))
                .then_some(Fault::Fails)
        });
    });
}

#[test]
fn redis_liveness_hung_trace_writes_do_not_delay_the_result() {
    let (_, waited) = deliver(|args| trace_write(args).then_some(Fault::Hangs));
    assert!(waited < REDIS_TIMEOUT, "delivery took {waited:?}");
}

#[test]
fn redis_liveness_hung_cache_write_delays_the_result_by_one_timeout() {
    let (_, waited) =
        deliver(|args| (trace_write(args) || result_write(args)).then_some(Fault::Hangs));
    assert!(waited < REDIS_TIMEOUT * 2, "delivery took {waited:?}");
}

/// More events than the queue holds, against a redis that takes none of them.
#[test]
fn redis_liveness_full_trace_queue_does_not_block() {
    let fixture = Fixture::with_faults(|args| trace_write(args).then_some(Fault::Hangs));
    let began = Instant::now();
    for event in 0..5000 {
        crate::status::started(&fixture.config, &fixture.request);
        let waited = began.elapsed();
        assert!(waited < REDIS_TIMEOUT, "event {event} waited: {waited:?}");
    }
}

fn lease_read(args: &[String]) -> bool {
    args[0] == "GET" && args[1].starts_with("caos:ticket-owner:")
}

/// Record `ticket` as pending on another server, which holds no lease here.
fn peer_ticket(fixture: &Fixture, ticket: &str) -> (String, String) {
    let key = ticket_key(&fixture.config, ticket);
    let state = format!("pending {}", "0".repeat(32));
    cache_set(&fixture.config.redis_addr, &key, &state).unwrap();
    (key, state)
}

fn result_of(fixture: &Fixture, ticket: &str) -> String {
    let answer =
        expression_result(&fixture.config, ticket).unwrap_or_else(|e| panic!("{}", e.message()));
    String::from_utf8(answer).unwrap()
}

#[test]
fn redis_liveness_failed_lease_read_does_not_end_a_ticket() {
    let fixture = Fixture::with_faults(|args| lease_read(args).then_some(Fault::Fails));
    let ticket = "c".repeat(40);
    peer_ticket(&fixture, &ticket);
    assert_eq!(result_of(&fixture, &ticket), "pending\n");
}

#[test]
fn redis_liveness_failed_lease_read_does_not_restart_a_ticket() {
    let fixture = Fixture::with_faults(|args| lease_read(args).then_some(Fault::Fails));
    let ticket = "e".repeat(40);
    let (key, pending) = peer_ticket(&fixture, &ticket);
    let config = std::sync::Arc::new(fixture.config.clone());
    let secrets = crate::secrets::Context::default();
    start_work(
        &config,
        &ticket,
        "run".to_string(),
        &secrets,
        None,
        |_, _, _| Ok("tree x".to_string()),
    )
    .unwrap_or_else(|e| panic!("{}", e.message()));
    // A start that took the ticket over would have rewritten it before
    // returning, under this server's name or with its outcome.
    let state = cache_get(&fixture.config.redis_addr, &key).unwrap();
    assert_eq!(state, Some(pending));
}

#[test]
fn redis_liveness_ticket_of_an_owner_without_a_lease_is_lost() {
    let fixture = Fixture::with_faults(|_| None);
    let ticket = "d".repeat(40);
    peer_ticket(&fixture, &ticket);
    assert_eq!(
        result_of(&fixture, &ticket),
        "failed 500 the server restarted before this finished; start it again\n"
    );
}

/// Run `scenario` in a child test process and return what it logged, which the
/// test harness keeps to itself otherwise. `None` in that child.
fn log_of(test: &str, scenario: fn()) -> Option<String> {
    const CHILD: &str = "CAOS_TEST_LOG_CHILD";
    if std::env::var_os(CHILD).is_some() {
        scenario();
        return None;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("compute::redis_liveness_tests::{test}")])
        .arg("--nocapture")
        .env(CHILD, "1")
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{log}");
    Some(log)
}

/// The lines of `log` that report `action` failing on a key under `prefix`.
fn warnings(log: &str, action: &str, prefix: &str) -> usize {
    let start = format!("warning: cannot {action} {prefix}");
    log.lines()
        .filter(|line| line.starts_with(&start) && line.contains("ERR injected"))
        .count()
}

#[test]
fn redis_liveness_failed_walk_memo_is_logged_and_the_walk_answers() {
    let log = log_of(
        "redis_liveness_failed_walk_memo_is_logged_and_the_walk_answers",
        || {
            let fixture = Fixture::with_faults(|args| {
                (matches!(args[0].as_str(), "GET" | "SET") && args[1].starts_with("caos:result:"))
                    .then_some(Fault::Fails)
            });
            let secrets = crate::secrets::Context::default();
            let answer = evaluate(&fixture.config, &fixture.request, "", &secrets, None, None)
                .unwrap_or_else(|e| panic!("{}", e.message()));
            assert_eq!(answer, format!("tree {}", fixture.request));
        },
    );
    let Some(log) = log else { return };
    assert_eq!(warnings(&log, "read", "caos:result:"), 1, "{log}");
    assert_eq!(warnings(&log, "write", "caos:result:"), 1, "{log}");
}

/// A registry that accepts every push and already holds an empty base image.
fn empty_registry() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut reader = BufReader::new(stream.unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut length = 0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let (status, body) = if request.starts_with("POST ") {
                ("202 Accepted", "")
            } else if request.starts_with("PUT ") {
                ("201 Created", "")
            } else if request.contains("/manifests/") {
                ("200 OK", r#"{"layers":[],"config":{"digest":"sha256:0"}}"#)
            } else {
                ("200 OK", r#"{"rootfs":{"diff_ids":[]}}"#)
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nLocation: /upload\r\nConnection: close\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(reply.as_bytes()).unwrap();
        }
    });
    url
}

#[test]
fn redis_liveness_failed_image_memo_is_logged_and_the_image_converts() {
    let log = log_of(
        "redis_liveness_failed_image_memo_is_logged_and_the_image_converts",
        || {
            let fixture = Fixture::with_faults(|args| {
                (matches!(args[0].as_str(), "GET" | "SET") && args[1].starts_with("caos:image:"))
                    .then_some(Fault::Fails)
            });
            let mut config = fixture.config.clone();
            config.registry_push_url = empty_registry();
            let repo = config.repo.to_thread_local();
            let entry = |name: &str, content: &str| gix::objs::tree::Entry {
                mode: gix::objs::tree::EntryKind::Blob.into(),
                filename: name.into(),
                oid: repo.write_blob(content).unwrap().detach(),
            };
            let base = format!("docker://registry.invalid/base@sha256:{}", "a".repeat(64));
            let tree = gix::objs::Tree {
                entries: vec![entry("base", &base), entry("config.json", "{}")],
            };
            let image = repo.write_object(&tree).unwrap().to_string();
            let converted = convert_git_image(&config, &image).unwrap();
            assert!(converted.starts_with("unused/caos@sha256:"), "{converted}");
        },
    );
    let Some(log) = log else { return };
    // Read once before the key's lock and once under it.
    assert_eq!(warnings(&log, "read", "caos:image:"), 2, "{log}");
    assert_eq!(warnings(&log, "write", "caos:image:"), 1, "{log}");
}

/// Linux drops the SYNs sent to a listener whose accept queue is full, which is
/// how a dead container address behaves.
#[cfg(target_os = "linux")]
#[test]
fn redis_liveness_connect_to_a_swallowing_address_is_bounded() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    // std asks for a long queue; a second `listen` shortens it.
    extern "C" {
        fn listen(fd: i32, backlog: i32) -> i32;
    }
    let fd = std::os::fd::AsRawFd::as_raw_fd(&listener);
    // SAFETY: `fd` is the listening socket `listener` owns.
    assert_eq!(unsafe { listen(fd, 1) }, 0);
    let mut queued = Vec::new();
    loop {
        match TcpStream::connect_timeout(&addr, Duration::from_millis(1500)) {
            Ok(stream) => queued.push(stream),
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => break,
            Err(e) => panic!("filling the accept queue: {e}"),
        }
        assert!(queued.len() < 10_000, "the accept queue never filled");
    }
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || done.send(redis_connect(&addr.to_string()).map(drop)));
    let outcome = wait
        .recv_timeout(REDIS_TIMEOUT + Duration::from_secs(5))
        .expect("connect did not return");
    assert!(outcome.is_err());
}

/// Remove `key` as Redis does when it is out of memory (`allkeys-lru`).
fn evict(fixture: &Fixture, key: &str) {
    let mut stream = redis_connect(&fixture.config.redis_addr).unwrap();
    stream.write_all(&resp_command(&["DEL", key])).unwrap();
    read_status_reply(&mut BufReader::new(stream)).unwrap();
}

/// A call that still runs here answers `pending` without its record, and its
/// outcome once it ends. A ticket nobody runs is still unknown.
#[test]
fn redis_liveness_evicted_ticket_of_a_running_call_is_pending() {
    let fixture = Fixture::with_faults(|_| None);
    let config = Arc::new(fixture.config.clone());
    let ticket = "9".repeat(40);
    let (release, wait) = mpsc::channel::<()>();
    start_work(
        &config,
        &ticket,
        "run".to_string(),
        &crate::secrets::Context::default(),
        None,
        move |_, _, _| {
            let _ = wait.recv();
            Ok("tree late".to_string())
        },
    )
    .unwrap_or_else(|e| panic!("{}", e.message()));
    let key = ticket_key(&config, &ticket);
    evict(&fixture, &key);
    assert_eq!(cache_get(&config.redis_addr, &key).unwrap(), None);
    assert_eq!(result_of(&fixture, &ticket), "pending\n");

    release.send(()).unwrap();
    let answer = wait_ticket(&config, &ticket).unwrap_or_else(|e| panic!("{}", e.message()));
    assert_eq!(String::from_utf8(answer).unwrap().trim(), "tree late");

    evict(&fixture, &key);
    let deadline = Instant::now() + Duration::from_secs(10);
    while live_tickets().lock().unwrap().contains_key(&ticket) {
        assert!(Instant::now() < deadline, "the ticket's thread never ended");
        std::thread::sleep(Duration::from_millis(5));
    }
    let unknown = expression_result(&config, &ticket).expect_err("unknown");
    assert!(unknown.message().contains("unknown ticket"));
}

/// A cancelled ticket answers at once, keeps that answer when its work ends, and
/// is not started again by a repeat of its start. Only its own caller can cancel
/// it.
#[test]
fn redis_liveness_cancelled_ticket_stays_cancelled() {
    let fixture = Fixture::with_faults(|_| None);
    let config = Arc::new(fixture.config.clone());
    let ticket = "f".repeat(40);
    let ours = crate::secrets::Context::of_clients(&["ours"]);
    let cancel = |secrets: &crate::secrets::Context| {
        let word = cancel_ticket(&config, &ticket, secrets);
        String::from_utf8(word.unwrap_or_else(|e| panic!("{}", e.message()))).unwrap()
    };
    assert_eq!(cancel(&ours), "unknown\n");

    let (release, wait) = mpsc::channel::<()>();
    start_work(
        &config,
        &ticket,
        "run".to_string(),
        &ours,
        None,
        move |_, _, secrets| {
            assert!(secrets.call().is_some(), "the work knows its call");
            let _ = wait.recv();
            Ok("tree late".to_string())
        },
    )
    .unwrap_or_else(|e| panic!("{}", e.message()));
    let theirs = crate::secrets::Context::of_clients(&["theirs"]);
    assert_eq!(cancel(&theirs), "not-yours\n");
    assert_eq!(result_of(&fixture, &ticket), "pending\n");
    assert_eq!(cancel(&ours), "cancelled\n");
    let answer = format!("{}\n", cancelled_state());
    assert_eq!(result_of(&fixture, &ticket), answer);
    evict(&fixture, &ticket_key(&config, &ticket));
    assert_eq!(result_of(&fixture, &ticket), answer);

    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while live_tickets().lock().unwrap().contains_key(&ticket) {
        assert!(Instant::now() < deadline, "the ticket's thread never ended");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(result_of(&fixture, &ticket), answer);
    start_work(
        &config,
        &ticket,
        "run".to_string(),
        &ours,
        None,
        |_, _, _| panic!("a repeat must not start a cancelled call"),
    )
    .unwrap_or_else(|e| panic!("{}", e.message()));
    assert!(!live_tickets().lock().unwrap().contains_key(&ticket));
    assert_eq!(cancel(&ours), "ended\n");
}

/// A harness cancels by session and call id, which reach only a call of its own
/// key, and a repeat of the call after a lost answer does not stand in the way.
#[test]
fn redis_liveness_a_named_call_is_cancelled_by_its_own_key_only() {
    let fixture = Fixture::with_faults(|_| None);
    let config = Arc::new(fixture.config.clone());
    let ours = crate::secrets::Context::of_clients(&["ours"]);
    let theirs = crate::secrets::Context::of_clients(&["theirs"]);
    let name = CallName {
        session: "cc/named".to_string(),
        tool_use_id: "toolu_1".to_string(),
    };
    let cancel = |secrets: &crate::secrets::Context| {
        cancel_named(&config, &name, secrets).unwrap_or_else(|e| panic!("{}", e.message()))
    };
    assert_eq!(cancel(&ours), CancelOutcome::Unknown);

    // Two keys with a call of this name each.
    let mut releases = Vec::new();
    let mut start = |ticket: &str, secrets: &crate::secrets::Context| {
        let (release, wait) = mpsc::channel::<()>();
        releases.push(release);
        start_work(
            &config,
            ticket,
            "run".to_string(),
            secrets,
            Some(name.clone()),
            move |_, _, _| {
                let _ = wait.recv();
                Ok("tree late".to_string())
            },
        )
        .unwrap_or_else(|e| panic!("{}", e.message()));
    };
    let (our_ticket, their_ticket) = ("1a".repeat(20), "2b".repeat(20));
    start(&their_ticket, &theirs);
    assert_eq!(cancel(&ours), CancelOutcome::NotYours);
    start(&our_ticket, &ours);
    start(&our_ticket, &ours);
    assert_eq!(cancel(&ours), CancelOutcome::Cancelled);
    let answer = format!("{}\n", cancelled_state());
    assert_eq!(result_of(&fixture, &our_ticket), answer);
    assert_eq!(result_of(&fixture, &their_ticket), "pending\n");
}

/// A ticket is named by its content, so a new call can have a cancelled one's. It
/// runs, also while the cancelled one is still ending, whose end changes nothing.
#[test]
fn redis_liveness_a_new_call_runs_after_the_same_one_was_cancelled() {
    let fixture = Fixture::with_faults(|_| None);
    let config = Arc::new(fixture.config.clone());
    let ours = crate::secrets::Context::of_clients(&["ours"]);
    let theirs = crate::secrets::Context::of_clients(&["theirs"]);
    let name = |id: &str| {
        Some(CallName {
            session: "cc/again".to_string(),
            tool_use_id: id.to_string(),
        })
    };
    let start = |ticket: &str, secrets: &crate::secrets::Context, name, answer: &'static str| {
        let (release, wait) = mpsc::channel::<()>();
        let work = move |_: &Arc<Config>, _: &str, _: &crate::secrets::Context| {
            let _ = wait.recv();
            Ok(answer.to_string())
        };
        start_work(&config, ticket, "run".to_string(), secrets, name, work)
            .unwrap_or_else(|e| panic!("{}", e.message()));
        release
    };
    let becomes = |ticket: &str, answer: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while result_of(&fixture, ticket) != answer {
            let now = result_of(&fixture, ticket);
            assert!(Instant::now() < deadline, "{now:?} is not {answer:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let cancelled = format!("{}\n", cancelled_state());
    let again = [
        ("3c".repeat(20), &ours, name("2")),
        ("4d".repeat(20), &theirs, name("1")),
        ("5e".repeat(20), &theirs, None),
    ];
    for (ticket, secrets, new_name) in again {
        let first = start(&ticket, &ours, name("1"), "tree first");
        let old = Arc::clone(&live_tickets().lock().unwrap()[&ticket]);
        let word = cancel_ticket(&config, &ticket, &ours);
        assert_eq!(
            word.unwrap_or_else(|e| panic!("{}", e.message())),
            b"cancelled\n"
        );

        // The same call, sent again.
        start(&ticket, &ours, name("1"), "tree repeat");
        assert_eq!(result_of(&fixture, &ticket), cancelled);

        let second = start(&ticket, secrets, new_name, "tree second");
        assert_eq!(result_of(&fixture, &ticket), "pending\n");
        // The first one's thread holds `old` until it has recorded its end.
        first.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&old) > 2 {
            assert!(Instant::now() < deadline, "the first call never ended");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(result_of(&fixture, &ticket), "pending\n");
        assert!(live_tickets().lock().unwrap().contains_key(&ticket));
        second.send(()).unwrap();
        becomes(&ticket, "ok tree second\n");
    }
}

fn trace_read(args: &[String]) -> bool {
    args[0] == "LRANGE" && args[1].starts_with("caos:trace:")
}

#[test]
fn redis_liveness_hung_trace_read_does_not_delay_session_call() {
    let fixture = Fixture::with_faults(|args| trace_read(args).then_some(Fault::Hangs));
    let began = Instant::now();
    crate::status::session_call(&fixture.config, &"1".repeat(40), "call", &"2".repeat(40));
    let waited = began.elapsed();
    assert!(waited < REDIS_TIMEOUT, "session_call took {waited:?}");
}

#[test]
fn redis_liveness_hung_trace_read_does_not_delay_phase() {
    let fixture = Fixture::with_faults(|args| trace_read(args).then_some(Fault::Hangs));
    let began = Instant::now();
    crate::status::phase(&fixture.config, &"3".repeat(40), Some("build"));
    let waited = began.elapsed();
    assert!(waited < REDIS_TIMEOUT, "phase took {waited:?}");
}

#[test]
fn redis_liveness_failed_trace_read_does_not_fail_session_call_or_phase() {
    let fixture = Fixture::with_faults(|args| trace_read(args).then_some(Fault::Fails));
    crate::status::session_call(&fixture.config, &"4".repeat(40), "call", &"5".repeat(40));
    crate::status::phase(&fixture.config, &"6".repeat(40), Some("build"));
}

fn kinds(record: &crate::status::Record) -> Vec<&str> {
    record.events.iter().map(|e| e.kind.as_str()).collect()
}

/// Calls made back to back, so that later ones are queued before earlier ones
/// have run.
#[test]
fn redis_liveness_session_and_phase_events_are_written_in_order() {
    let fixture = Fixture::with_faults(|_| None);
    let config = &fixture.config;

    let session = "7".repeat(40);
    crate::status::session_call(config, &session, "first", &"8".repeat(40));
    crate::status::session_call(config, &session, "second", &"9".repeat(40));
    let record = crate::status::read(config, &session);
    assert_eq!(kinds(&record), ["requested", "started", "child", "child"]);

    let parent = "a".repeat(40);
    crate::status::phase(config, &parent, Some("one"));
    crate::status::phase(config, &parent, Some("two"));
    crate::status::phase(config, &parent, None);
    let phases = crate::status::read(config, &parent).children();
    let names: Vec<&str> = phases.iter().map(|(_, name, _)| name.as_str()).collect();
    assert_eq!(names, ["one", "two"]);
    for (_, name, id) in &phases {
        let record = crate::status::read(config, id);
        assert_eq!(kinds(&record), ["requested", "started", "ended"], "{name}");
    }
}

fn layer_memo(args: &[String]) -> bool {
    matches!(args[0].as_str(), "GET" | "SET") && args[1].starts_with("caos:layer:")
}

/// Convert a one-file layer that no other test converts, so that none shares its
/// per-key lock.
fn convert_layer(fixture: &Fixture) {
    let mut config = fixture.config.clone();
    config.registry_push_url = empty_registry();
    let blob = store_git_blob(&config, config.cache_namespace.as_bytes()).unwrap();
    let file = named_entry("file", gix::objs::tree::EntryKind::Blob.into(), blob);
    let layer = store_git_tree(&config, vec![file]).unwrap().to_string();
    let (digest, size) = ensure_layer(&config, &layer).unwrap();
    assert!(digest.starts_with("sha256:"), "{digest}");
    assert!(size > 0);
}

#[test]
fn redis_liveness_failed_layer_memo_is_logged_and_the_layer_converts() {
    let log = log_of(
        "redis_liveness_failed_layer_memo_is_logged_and_the_layer_converts",
        || {
            let fixture = Fixture::with_faults(|args| layer_memo(args).then_some(Fault::Fails));
            convert_layer(&fixture);
        },
    );
    let Some(log) = log else { return };
    // Read once before the key's lock and once under it.
    assert_eq!(warnings(&log, "read", "caos:layer:"), 2, "{log}");
    assert_eq!(warnings(&log, "write", "caos:layer:"), 1, "{log}");
}

/// Two reads and one write, each given up after its timeout.
#[test]
fn redis_liveness_hung_layer_memo_delays_the_layer_by_three_timeouts() {
    let fixture = Fixture::with_faults(|args| layer_memo(args).then_some(Fault::Hangs));
    let began = Instant::now();
    convert_layer(&fixture);
    let waited = began.elapsed();
    assert!(waited >= REDIS_TIMEOUT * 3, "no fault: {waited:?}");
    assert!(waited < REDIS_TIMEOUT * 4, "conversion took {waited:?}");
}

fn expression_memo(args: &[String]) -> bool {
    matches!(args[0].as_str(), "HGET" | "HSET") && args[1].starts_with("caos:eval:")
}

/// Walk a tree whose one expression dispatches nothing.
fn walk_one_expression(fixture: &Fixture) {
    let config = &fixture.config;
    let tree = |name: &str, content: &str| {
        let blob = store_git_blob(config, content.as_bytes()).unwrap();
        let entry = named_entry(name, gix::objs::tree::EntryKind::Blob.into(), blob);
        store_git_tree(config, vec![entry]).unwrap().to_string()
    };
    let root = tree(".caos-expr", "graft --in:@=. --x=y\n");
    let secrets = crate::secrets::Context::default();
    let answer = evaluate(config, &root, "", &secrets, None, None)
        .unwrap_or_else(|e| panic!("{}", e.message()));
    assert_eq!(answer, format!("tree {}", tree("x", "y")));
}

#[test]
fn redis_liveness_failed_expression_memo_is_logged_and_the_walk_answers() {
    let log = log_of(
        "redis_liveness_failed_expression_memo_is_logged_and_the_walk_answers",
        || {
            let fixture =
                Fixture::with_faults(|args| expression_memo(args).then_some(Fault::Fails));
            walk_one_expression(&fixture);
        },
    );
    let Some(log) = log else { return };
    for action in ["reading", "recording"] {
        let start = format!("eval cache: {action} ");
        let logged = log
            .lines()
            .filter(|line| line.starts_with(&start) && line.contains("ERR injected"))
            .count();
        assert_eq!(logged, 1, "{action}: {log}");
    }
}

/// One read and one write, each given up after its timeout.
#[test]
fn redis_liveness_hung_expression_memo_delays_the_walk_by_two_timeouts() {
    let fixture = Fixture::with_faults(|args| expression_memo(args).then_some(Fault::Hangs));
    let began = Instant::now();
    walk_one_expression(&fixture);
    let waited = began.elapsed();
    assert!(waited >= REDIS_TIMEOUT * 2, "no fault: {waited:?}");
    assert!(waited < REDIS_TIMEOUT * 3, "the walk took {waited:?}");
}

fn keys_in_use_write(args: &[String]) -> bool {
    args[0] == "ZADD" && args[1].starts_with("caos:secret-readers:active:")
}

/// Admit a request whose reader key holds an empty store, which is what makes
/// the key one to record.
fn admit_held_key(fixture: &Fixture) {
    let config = &fixture.config;
    let key = "a".repeat(64);
    let tree = store_git_tree(config, Vec::new()).unwrap().to_string();
    let updated = Command::new("git")
        .arg("--git-dir")
        .arg(&config.secrets_git)
        .args(["update-ref", &format!("refs/keys/{key}"), &tree])
        .status()
        .unwrap();
    assert!(updated.success());
    let context = crate::secrets::Context::admit(config, &key, None)
        .unwrap_or_else(|e| panic!("{}", e.message()));
    assert_eq!(
        context.reader_digests(),
        [crate::blacklist::key_digest(&key)]
    );
}

#[test]
fn redis_liveness_failed_keys_in_use_write_is_logged_and_the_request_is_admitted() {
    let log = log_of(
        "redis_liveness_failed_keys_in_use_write_is_logged_and_the_request_is_admitted",
        || {
            let fixture =
                Fixture::with_faults(|args| keys_in_use_write(args).then_some(Fault::Fails));
            admit_held_key(&fixture);
        },
    );
    let Some(log) = log else { return };
    let logged = log
        .lines()
        .filter(|line| line.starts_with("secrets: cannot record the reader keys in use: "))
        .filter(|line| line.contains("ERR injected"))
        .count();
    assert_eq!(logged, 1, "{log}");
}

#[test]
fn redis_liveness_hung_keys_in_use_write_delays_admission_by_one_timeout() {
    let fixture = Fixture::with_faults(|args| keys_in_use_write(args).then_some(Fault::Hangs));
    let began = Instant::now();
    admit_held_key(&fixture);
    let waited = began.elapsed();
    assert!(waited >= REDIS_TIMEOUT, "no fault: {waited:?}");
    assert!(waited < REDIS_TIMEOUT * 2, "admission took {waited:?}");
}
