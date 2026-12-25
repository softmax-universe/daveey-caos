//! Threads that nobody waits for: one per request, and those of started jobs.
//!
//! Dropping a `JoinHandle` detaches its thread, and in glibc before 2.43 that
//! can crash the process: a thread that ends at that very moment frees the
//! memory `pthread_detach` still reads (glibc bug 19951). So every handle is
//! kept, and the threads that have ended are joined when the next one starts.
use std::io;
use std::sync::Mutex;
use std::thread::{Builder, JoinHandle};

static STARTED: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// Run `work` on its own thread. A panic in it ends only that thread.
pub(crate) fn start(builder: Builder, work: impl FnOnce() + Send + 'static) -> io::Result<()> {
    start_in(&STARTED, builder, work)
}

fn start_in(
    started: &Mutex<Vec<JoinHandle<()>>>,
    builder: Builder,
    work: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    let handle = builder.spawn(work)?;
    let ended: Vec<_> = {
        let mut started = started.lock().unwrap_or_else(|e| e.into_inner());
        let ended = started
            .extract_if(.., |handle| handle.is_finished())
            .collect();
        started.push(handle);
        ended
    };
    for handle in ended {
        // `is_finished` is true a moment before the thread is gone, so this
        // waits that long at most. A panic has been printed already.
        let _ = handle.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn ended_threads_are_joined_and_running_ones_kept() {
        let started = Mutex::new(Vec::new());
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        start_in(&started, Builder::new(), move || {
            let _ = stopped.recv();
        })
        .unwrap();
        for i in 0..500 {
            start_in(&started, Builder::new(), move || {
                assert!(i != 7, "expected: one of them panics");
            })
            .unwrap();
        }
        let short_ones_ended = || {
            let started = started.lock().unwrap();
            started.iter().filter(|h| !h.is_finished()).count() == 1
        };
        while !short_ones_ended() {
            std::thread::sleep(Duration::from_millis(1));
        }
        start_in(&started, Builder::new(), || {}).unwrap();
        // The one that still runs, and the one just started.
        assert_eq!(started.lock().unwrap().len(), 2);
        stop.send(()).unwrap();
    }
}
