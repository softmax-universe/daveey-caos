//! Threads for requests, sub-runs and tickets, used again and again.
//!
//! There is no limit on them: a request may wait for one that comes later (a
//! worker fetches its inputs while its `/run` is still being served), so with a
//! fixed number the server could stand still.
//!
//! Nobody joins these threads, and in glibc before the fix of its bug 19951
//! (2.39 has the bug) that is not safe for a thread that ends at once:
//! `pthread_detach` still reads the thread's memory after it let go of it. If the
//! thread has ended by then and its stack is unmapped, the process dies. glibc
//! keeps only 40 MiB of old stacks, less than one of ours, so they are unmapped
//! soon. A thread that waits for more work first is still there. The musl that the
//! nix build links does not have this bug.

use std::collections::VecDeque;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

type Job = Box<dyn FnOnce() + Send>;

/// How long a thread waits for more work before it ends.
const IDLE: Duration = Duration::from_secs(10);

struct Pool {
    idle_for: Duration,
    state: Mutex<State>,
    more: Condvar,
}

#[derive(Default)]
struct State {
    /// Each of these is for an idle thread that was woken.
    jobs: VecDeque<Job>,
    idle: usize,
}

/// Runs `job` now, on an idle thread or else a new one. If no thread can be
/// started, it is dropped.
pub(crate) fn run(job: impl FnOnce() + Send + 'static) -> io::Result<()> {
    static POOL: OnceLock<Arc<Pool>> = OnceLock::new();
    POOL.get_or_init(|| Pool::new(IDLE)).run(Box::new(job))
}

impl Pool {
    fn new(idle_for: Duration) -> Arc<Self> {
        Arc::new(Self {
            idle_for,
            state: Mutex::default(),
            more: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn run(self: &Arc<Self>, job: Job) -> io::Result<()> {
        {
            let mut state = self.lock();
            // A thread that was woken counts as idle until it has taken its job.
            if state.idle > state.jobs.len() {
                state.jobs.push_back(job);
                // The woken thread needs the lock at once.
                drop(state);
                self.more.notify_one();
                return Ok(());
            }
        }
        let pool = Arc::clone(self);
        std::thread::Builder::new()
            .stack_size(crate::compute::EVAL_STACK_BYTES)
            .spawn(move || pool.work(job))
            .map(drop)
    }

    fn work(&self, mut job: Job) {
        loop {
            // A panic has been reported by now, and ends only this job.
            let _ = catch_unwind(AssertUnwindSafe(job));
            let mut state = self.lock();
            state.idle += 1;
            let nothing = |state: &mut State| state.jobs.is_empty();
            let waited = self.more.wait_timeout_while(state, self.idle_for, nothing);
            state = waited.unwrap().0;
            state.idle -= 1;
            match state.jobs.pop_front() {
                Some(next) => job = next,
                None => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::{mpsc, Barrier};
    use std::thread::{current, sleep, ThreadId};

    const LONG: Duration = Duration::from_secs(30);

    fn run_here(pool: &Arc<Pool>) -> ThreadId {
        let (tell, told) = mpsc::channel();
        let job = move || tell.send(current().id()).unwrap();
        pool.run(Box::new(job)).unwrap();
        told.recv_timeout(LONG).unwrap()
    }

    fn until_idle(pool: &Pool, threads: usize) {
        for _ in 0..3000 {
            let state = pool.lock();
            if state.idle == threads && state.jobs.is_empty() {
                return;
            }
            drop(state);
            sleep(Duration::from_millis(10));
        }
        panic!("{} idle threads, not {threads}", pool.lock().idle);
    }

    #[test]
    fn a_thread_is_used_again_also_after_a_panic() {
        let pool = Pool::new(LONG);
        let first = run_here(&pool);
        until_idle(&pool, 1);
        pool.run(Box::new(|| panic!("on purpose"))).unwrap();
        until_idle(&pool, 1);
        assert_eq!(run_here(&pool), first);
    }

    /// Jobs that wait for each other all run, however many threads were idle.
    #[test]
    fn no_job_waits_for_another_to_end() {
        const JOBS: usize = 16;
        let pool = Pool::new(LONG);
        for _ in 0..200 {
            let all = Arc::new(Barrier::new(JOBS));
            let (tell, told) = mpsc::channel();
            for _ in 0..JOBS {
                let (all, tell) = (Arc::clone(&all), tell.clone());
                let job = move || {
                    all.wait();
                    tell.send(current().id()).unwrap();
                };
                pool.run(Box::new(job)).unwrap();
            }
            let threads: HashSet<_> = (0..JOBS)
                .map(|_| told.recv_timeout(LONG).unwrap())
                .collect();
            assert_eq!(threads.len(), JOBS);
        }
    }

    #[test]
    fn idle_threads_end() {
        let pool = Pool::new(Duration::from_millis(50));
        run_here(&pool);
        // The threads hold it too.
        for _ in 0..3000 {
            if Arc::strong_count(&pool) == 1 {
                assert_eq!(pool.lock().idle, 0);
                run_here(&pool);
                return;
            }
            sleep(Duration::from_millis(10));
        }
        panic!("the thread did not end");
    }
}
