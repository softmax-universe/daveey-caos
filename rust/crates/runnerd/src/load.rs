//! How busy this machine's processors are, which `runnerd` says with each poll
//! so that the server can choose the machine with the most of them free
//! (design/runner-protocol.md). A guess that is off costs a job some speed,
//! never its place: a runner that cannot tell says nothing.

use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Processor use is averaged over this long. Shorter follows single commands,
/// longer sees a new job too late.
const WINDOW: Duration = Duration::from_secs(10);

/// The kernel's clock ticks of all processors since boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ticks {
    total: u64,
    idle: u64,
}

/// The `cpu` line of `/proc/stat`. Waiting for a disk counts as idle; `guest`
/// ticks are left out, for `user` has them already.
fn parse_ticks(stat: &str) -> Option<Ticks> {
    let line = stat.lines().find_map(|line| line.strip_prefix("cpu "))?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .take(8)
        .map(|field| field.parse().ok())
        .collect::<Option<_>>()?;
    Some(Ticks {
        total: fields.iter().sum(),
        idle: fields.get(3)? + fields.get(4)?,
    })
}

/// How many thousandths of `processors` were free between two readings.
fn free_between(before: Ticks, after: Ticks, processors: usize) -> Option<u64> {
    let total = after.total.checked_sub(before.total).filter(|t| *t > 0)?;
    // The kernel's idle count may step back a little.
    let idle = after.idle.saturating_sub(before.idle).min(total);
    Some(idle * 1000 * processors as u64 / total)
}

struct Meter {
    /// Names the machine for as long as it is up, to every runner on it.
    machine: String,
    free: Arc<Mutex<Option<u64>>>,
}

impl Meter {
    fn start() -> Option<Meter> {
        let machine = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        let processors = std::thread::available_parallelism().ok()?.get();
        let read = || parse_ticks(&std::fs::read_to_string("/proc/stat").ok()?);
        let mut before = read()?;
        let free = Arc::new(Mutex::new(None));
        let shared = Arc::clone(&free);
        std::thread::spawn(move || loop {
            std::thread::sleep(WINDOW);
            let after = read();
            *shared.lock().expect("processor meter") =
                after.and_then(|after| free_between(before, after, processors));
            before = after.unwrap_or(before);
        });
        Some(Meter {
            machine: machine.trim().to_string(),
            free,
        })
    }
}

/// What a poll says about this machine: `{"id", "free_millicpus"}`, or nothing
/// where that is not known (yet).
pub(crate) fn machine() -> Option<serde_json::Value> {
    static METER: OnceLock<Option<Meter>> = OnceLock::new();
    let meter = METER.get_or_init(Meter::start).as_ref()?;
    let free = (*meter.free.lock().expect("processor meter"))?;
    Some(serde_json::json!({ "id": meter.machine, "free_millicpus": free }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_processors_come_from_the_ticks_between_two_readings() {
        let before = parse_ticks("cpu  100 0 50 800 50 0 0 0 7 0\ncpu0 1 2 3 4\n").unwrap();
        assert_eq!(
            before,
            Ticks {
                total: 1000,
                idle: 850
            }
        );
        // 300 of 400 ticks were idle: 12 of 16 processors.
        let after = parse_ticks("cpu  180 0 70 1090 60 0 0 0 9 0\n").unwrap();
        assert_eq!(free_between(before, after, 16), Some(12_000));
        assert_eq!(free_between(before, before, 16), None);
        assert_eq!(parse_ticks("cpu  1 2 3\n"), None);
        assert_eq!(parse_ticks("intr 5\n"), None);
    }
}
