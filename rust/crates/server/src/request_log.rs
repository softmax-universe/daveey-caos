//! One line in the server's log for each request that was refused, failed or slow,
//! so that a client's trouble can be looked up here by its time.
//!
//! A line has the time, the kind of request, the status and how long it took. It
//! never has a name, a hash, a header or a message: refs can be hidden, and the log
//! is read by more people than they are. A question whose usual answer is "not there"
//! is not trouble, so a 404 for an object or a ref leaves no line.

use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tiny_http::{Method, Request};

/// Above this, a request that waits for nobody's work is slow.
const SLOW: Duration = Duration::from_secs(2);

/// At most this many lines a second; the rest is counted.
const LINES: u32 = 20;

/// Kinds of requests that only read or write the store. All others may wait for a
/// job, so their time says nothing.
const STORE: [&str; 7] = [
    "object",
    "objects",
    "read",
    "ref",
    "info",
    "git-upload-pack",
    "git-receive-pack",
];

pub(crate) struct Entry {
    method: &'static str,
    kind: String,
    started: Instant,
    pub(crate) status: u16,
}

impl Entry {
    pub(crate) fn new(request: &Request) -> Self {
        Entry {
            method: method(request.method()),
            kind: kind(request.url()),
            started: Instant::now(),
            status: 200,
        }
    }

    pub(crate) fn finish(self) {
        let took = self.started.elapsed();
        if !worth_a_line(&self.kind, self.status, took) {
            return;
        }
        static LIMIT: Mutex<Limit> = Mutex::new(Limit {
            second: 0,
            lines: 0,
        });
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let missed = match LIMIT.lock().unwrap().take(now.as_secs()) {
            Some(missed) => missed,
            None => return,
        };
        if missed > 0 {
            eprintln!("request: {missed} more lines left out before this one");
        }
        eprintln!(
            "request: {} {} /{} {} after {} ms",
            utc(now),
            self.method,
            self.kind,
            self.status,
            took.as_millis()
        );
    }
}

fn worth_a_line(kind: &str, status: u16, took: Duration) -> bool {
    let question = matches!(kind, "object" | "ref");
    (status >= 400 && !(status == 404 && question)) || (took >= SLOW && STORE.contains(&kind))
}

/// The first part of the path if it can be the name of an endpoint, and never more:
/// what comes behind it can be a hash or a name.
fn kind(url: &str) -> String {
    let path = url.split('?').next().unwrap_or("");
    let first = path.trim_start_matches('/').split('/').next().unwrap_or("");
    let plain = first.len() <= 20 && first.bytes().all(|b| b.is_ascii_lowercase() || b == b'-');
    if plain { first } else { "?" }.to_string()
}

fn method(method: &Method) -> &'static str {
    match method {
        Method::Get => "GET",
        Method::Head => "HEAD",
        Method::Post => "POST",
        Method::Put
        | Method::Delete
        | Method::Connect
        | Method::Options
        | Method::Trace
        | Method::Patch
        | Method::NonStandard(_) => "?",
    }
}

struct Limit {
    second: u64,
    lines: u32,
}

impl Limit {
    /// Whether there is room for a line in this second, and how many lines the last
    /// second with lines had to leave out.
    fn take(&mut self, second: u64) -> Option<u32> {
        let mut missed = 0;
        if self.second != second {
            missed = self.lines.saturating_sub(LINES);
            self.second = second;
            self.lines = 0;
        }
        self.lines += 1;
        (self.lines <= LINES).then_some(missed)
    }
}

/// `2026-12-25T21:51:55.110Z`.
fn utc(since_epoch: Duration) -> String {
    let seconds = since_epoch.as_secs();
    // Days to a date, with years that begin in March (Howard Hinnant, "civil_from_days").
    let days = seconds / 86_400 + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * from_march + 2) / 5 + 1;
    let month = (from_march + 2) % 12 + 1;
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3_600 % 24,
        seconds / 60 % 60,
        seconds % 60,
        since_epoch.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_time_is_a_date() {
        for (seconds, want) in [
            (0, "1970-01-01T00:00:00.007Z"),
            (951_782_399, "2000-02-28T23:59:59.007Z"),
            (951_782_400, "2000-02-29T00:00:00.007Z"),
            (1_798_235_515, "2026-12-25T21:51:55.007Z"),
            (1_798_761_600, "2027-01-01T00:00:00.007Z"),
        ] {
            assert_eq!(utc(Duration::new(seconds, 7_000_000)), want);
        }
    }

    #[test]
    fn a_line_names_no_ref_and_no_object() {
        assert_eq!(kind("/ref?name=refs/hidden/one"), "ref");
        assert_eq!(kind("/object/0123abcd"), "object");
        assert_eq!(kind("/info/refs?service=git-upload-pack"), "info");
        assert_eq!(kind("/0123abcd"), "?");
        assert_eq!(kind("/A\nforged line"), "?");
    }

    #[test]
    fn trouble_gets_a_line_and_a_usual_answer_does_not() {
        let quick = Duration::from_millis(5);
        assert!(worth_a_line("ref", 409, quick));
        assert!(worth_a_line("objects", 413, quick));
        assert!(worth_a_line("status", 404, quick));
        assert!(!worth_a_line("object", 404, quick));
        assert!(!worth_a_line("ref", 200, quick));
        assert!(worth_a_line("ref", 200, SLOW));
        assert!(!worth_a_line("run", 200, SLOW));
    }

    #[test]
    fn a_flood_is_counted() {
        let mut limit = Limit {
            second: 0,
            lines: 0,
        };
        let written = (0..LINES + 5).filter(|_| limit.take(7).is_some()).count();
        assert_eq!(written, LINES as usize);
        assert_eq!(limit.take(8), Some(5));
        assert_eq!(limit.take(8), Some(0));
    }
}
