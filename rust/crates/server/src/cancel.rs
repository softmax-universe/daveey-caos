//! Ending a started call whose caller has given up (`POST /cancel/<ticket>`).
//!
//! A [`Call`] is what one ticket started. It follows the request into every
//! sub-run and evaluation (`secrets::Context`), so each job knows the call it
//! is for, and a run that others joined knows whose it is. Cancelling is all or
//! nothing: either the call is over and nothing more starts for it, or nothing
//! has changed and the answer says why.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::HttpError;

/// The answer to `POST /cancel/<ticket>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CancelOutcome {
    /// The call is over: its waiting jobs are gone, the runners of its running
    /// ones are being told, and a late repeat of its start runs nothing.
    Cancelled,
    /// It had finished, or its server is gone.
    Ended,
    /// No call has this ticket.
    Unknown,
    /// Another server runs it.
    Elsewhere,
    /// It was started with other SecretReaderKeys, or with none.
    NotYours,
    /// Another caller started the same call, or waits for a run of it.
    Shared,
    /// It has a job for a Mac or another device, whose work is not in a
    /// container that can be taken away.
    HostJob,
    /// A long-lived instance runs a job of it, and holds more than that job.
    Instance,
    /// A job of it is with a runner that never asks whether it still has it.
    RunnerNotListening,
}

impl CancelOutcome {
    /// The word on the wire (spec/http-api.md).
    pub(crate) fn word(self) -> &'static str {
        match self {
            CancelOutcome::Cancelled => "cancelled",
            CancelOutcome::Ended => "ended",
            CancelOutcome::Unknown => "unknown",
            CancelOutcome::Elsewhere => "elsewhere",
            CancelOutcome::NotYours => "not-yours",
            CancelOutcome::Shared => "shared",
            CancelOutcome::HostJob => "host-job",
            CancelOutcome::Instance => "instance",
            CancelOutcome::RunnerNotListening => "runner-not-listening",
        }
    }
}

/// What a caller of a cancelled call is told.
const CANCELLED: &str = "its caller cancelled this call";
const CANCELLED_STATUS: u16 = 499;

/// The error every part of a cancelled call ends with.
pub(crate) fn cancelled_error() -> HttpError {
    HttpError::new(CANCELLED_STATUS, CANCELLED)
}

/// How a cancelled call's ticket is recorded: an ordinary failure to whoever
/// reads it, also to a server that does not know of cancelling.
pub(crate) fn cancelled_state() -> String {
    format!("failed {CANCELLED_STATUS} {CANCELLED}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Running,
    Cancelled,
    Ended,
}

/// How a harness names a call it makes over MCP. It learns the ticket only with
/// the answer, so this is what it can cancel by. Not a secret: whoever knows it
/// still needs the call's keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CallName {
    pub(crate) session: String,
    pub(crate) tool_use_id: String,
}

#[derive(Debug)]
struct CallState {
    phase: Phase,
    /// The ticket was started again, by what may be a second caller
    /// ([`Call::started_again`]).
    started_again: bool,
    /// Requests of others that wait for a run of this call now.
    outsiders: usize,
}

/// The work of one ticket. Its lock is taken inside the flight table's and the
/// rendezvous state's, and nothing is locked inside it.
#[derive(Debug)]
pub(crate) struct Call {
    /// The keys it was started with (`secrets::Context::clients`).
    clients: Vec<String>,
    name: Option<CallName>,
    state: Mutex<CallState>,
}

impl Call {
    pub(crate) fn new(clients: &[String], name: Option<CallName>) -> Arc<Call> {
        Arc::new(Call {
            clients: clients.to_vec(),
            name,
            state: Mutex::new(CallState {
                phase: Phase::Running,
                started_again: false,
                outsiders: 0,
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, CallState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether a start with the keys `clients` under `name` can be this call,
    /// sent again. Without a name it may as well be a second caller.
    pub(crate) fn is_repeated_by(&self, clients: &[String], name: Option<&CallName>) -> bool {
        self.name.as_ref() == name && self.clients == clients
    }

    /// The same ticket was started with the keys `clients` under `name`. With the
    /// name and keys of the first start it is the same call, sent again because
    /// an answer was lost. Without a name nothing tells that from a second
    /// caller, so it counts as one.
    pub(crate) fn started_again(&self, clients: &[String], name: Option<&CallName>) {
        if name.is_none() || !self.is_repeated_by(clients, name) {
            self.state().started_again = true;
        }
    }

    pub(crate) fn is_named(&self, name: &CallName) -> bool {
        self.name.as_ref() == Some(name)
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.state().phase == Phase::Cancelled
    }

    /// The call's work is over. Returns whether it had been cancelled, which it
    /// can no longer be from here on.
    pub(crate) fn end(&self) -> bool {
        let mut state = self.state();
        if state.phase == Phase::Running {
            state.phase = Phase::Ended;
        }
        state.phase == Phase::Cancelled
    }

    /// A request that is not of this call is about to wait for a run of it.
    /// `None` once the call is cancelled: that run's outcome is not for others.
    pub(crate) fn outsider(self: &Arc<Self>) -> Option<Outsider> {
        let mut state = self.state();
        if state.phase == Phase::Cancelled {
            return None;
        }
        state.outsiders += 1;
        Some(Outsider(Arc::clone(self)))
    }

    /// Cancel for a caller with the keys `clients`, unless `obstacle` (what its
    /// jobs say) or the call itself speaks against it.
    pub(crate) fn cancel(
        &self,
        clients: &[String],
        obstacle: Option<CancelOutcome>,
    ) -> CancelOutcome {
        if self.clients.is_empty() || self.clients != clients {
            return CancelOutcome::NotYours;
        }
        let mut state = self.state();
        match state.phase {
            Phase::Cancelled => return CancelOutcome::Cancelled,
            Phase::Ended => return CancelOutcome::Ended,
            Phase::Running => {}
        }
        if state.started_again || state.outsiders > 0 {
            return CancelOutcome::Shared;
        }
        if let Some(obstacle) = obstacle {
            return obstacle;
        }
        state.phase = Phase::Cancelled;
        CancelOutcome::Cancelled
    }
}

/// Another's request, for as long as it waits for a run of the call.
pub(crate) struct Outsider(Arc<Call>);

impl Drop for Outsider {
    fn drop(&mut self) {
        self.0.state().outsiders -= 1;
    }
}

/// Whether two requests are of the same call. Requests without one never are.
pub(crate) fn same_call(a: Option<&Arc<Call>>, b: Option<&Arc<Call>>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if Arc::ptr_eq(a, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> Vec<String> {
        vec![name.to_string()]
    }

    #[test]
    fn only_the_keys_that_started_it_cancel_it() {
        let call = Call::new(&key("a"), None);
        assert_eq!(call.cancel(&key("b"), None), CancelOutcome::NotYours);
        assert_eq!(call.cancel(&[], None), CancelOutcome::NotYours);
        assert!(!call.is_cancelled());
        assert_eq!(call.cancel(&key("a"), None), CancelOutcome::Cancelled);
        assert!(call.is_cancelled());
        // A repeated request gets the same answer.
        assert_eq!(call.cancel(&key("a"), None), CancelOutcome::Cancelled);
        // One started without a key is nobody's.
        assert_eq!(
            Call::new(&[], None).cancel(&[], None),
            CancelOutcome::NotYours
        );
    }

    #[test]
    fn a_call_others_wait_for_is_spared_while_they_wait() {
        let call = Call::new(&key("a"), None);
        let outsider = call.outsider().unwrap();
        assert_eq!(call.cancel(&key("a"), None), CancelOutcome::Shared);
        drop(outsider);
        assert_eq!(call.cancel(&key("a"), None), CancelOutcome::Cancelled);
        assert!(call.outsider().is_none());

        let twice = Call::new(&key("a"), None);
        twice.started_again(&key("a"), None);
        assert_eq!(twice.cancel(&key("a"), None), CancelOutcome::Shared);
    }

    #[test]
    fn an_obstacle_leaves_the_call_as_it_was() {
        let call = Call::new(&key("a"), None);
        let refused = call.cancel(&key("a"), Some(CancelOutcome::HostJob));
        assert_eq!(refused, CancelOutcome::HostJob);
        assert!(!call.is_cancelled());
        assert!(!call.end());
        assert_eq!(call.cancel(&key("a"), None), CancelOutcome::Ended);
    }

    /// A call whose answer was lost is sent again under the same name. That is
    /// no second caller; the same name from another key is.
    #[test]
    fn a_named_call_may_be_repeated() {
        let name = |id: &str| CallName {
            session: "cc/s".to_string(),
            tool_use_id: id.to_string(),
        };
        let call = Call::new(&key("a"), Some(name("1")));
        call.started_again(&key("a"), Some(&name("1")));
        assert_eq!(call.cancel(&key("a"), None), CancelOutcome::Cancelled);
        for (keys, other) in [
            (key("a"), Some(name("2"))),
            (key("a"), None),
            (key("b"), Some(name("1"))),
        ] {
            let call = Call::new(&key("a"), Some(name("1")));
            call.started_again(&keys, other.as_ref());
            assert_eq!(call.cancel(&key("a"), None), CancelOutcome::Shared);
        }
    }
}
