//! Redis faults on the way to a result (ENGINEERING.md, "Optional work stays off
//! liveness paths"): the writes that fail, the writes that never return, and a
//! redis whose address swallows connections.
use super::native_identity_tests::{digest, Fault, Faults, Fixture};
use super::*;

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
    let answer = expression_result(&fixture.config, ticket)
        .unwrap_or_else(|e| panic!("{}", e.message()));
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
    start_work(&config, &ticket, "run".to_string(), |_, _| {
        Ok("tree x".to_string())
    })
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
