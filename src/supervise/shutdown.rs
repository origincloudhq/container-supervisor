//! The OS shutting down, as the rest of the supervisor sees it.

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// No container is being started, run or stopped.
    Idle,
    /// A start of the container is under way.
    Running,
    /// Shutdown was requested; nothing new starts.
    Requested,
}

/// What a request for shutdown found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// No container: there is nothing to stop.
    Idle,
    /// A start is under way: its container has to be stopped.
    Running,
    /// Shutdown had been requested before.
    Already,
}

/// Shared by the supervision loop, which asks whether to go on, and the
/// thread that waits for `SIGTERM`, which says to stop.
///
/// A start only begins while no shutdown was requested ([`begin_run`]), and
/// a request that finds a start under way tells the caller to stop its
/// container. Between the two no container is missed.
///
/// [`begin_run`]: Shutdown::begin_run
pub struct Shutdown {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    phase: Phase,
    /// A start is under way, whether or not shutdown was requested since.
    active: bool,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self::new()
    }
}

impl Shutdown {
    pub fn new() -> Self {
        Shutdown {
            state: Mutex::new(State {
                phase: Phase::Idle,
                active: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Marks a start as under way. `false` if shutdown was requested: then
    /// nothing may start.
    pub fn begin_run(&self) -> bool {
        let mut state = self.lock();
        if state.phase == Phase::Requested {
            return false;
        }
        state.phase = Phase::Running;
        state.active = true;
        true
    }

    /// The start is over, its task gone.
    pub fn end_run(&self) {
        let mut state = self.lock();
        if state.phase == Phase::Running {
            state.phase = Phase::Idle;
        }
        state.active = false;
        drop(state);
        self.changed.notify_all();
    }

    /// Waits until no start is under way, for at most `duration`. `true` if
    /// none is.
    pub fn wait_idle(&self, duration: Duration) -> bool {
        let state = self.lock();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, duration, |state| state.active)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !state.active
    }

    /// Requests shutdown and says what was going on.
    pub fn request(&self) -> Found {
        let mut state = self.lock();
        let found = match state.phase {
            Phase::Idle => Found::Idle,
            Phase::Running => Found::Running,
            Phase::Requested => Found::Already,
        };
        state.phase = Phase::Requested;
        drop(state);
        self.changed.notify_all();
        found
    }

    pub fn requested(&self) -> bool {
        self.lock().phase == Phase::Requested
    }

    /// Waits `duration`, or until shutdown is requested. `true` if it was.
    pub fn pause(&self, duration: Duration) -> bool {
        let state = self.lock();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, duration, |state| state.phase != Phase::Requested)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.phase == Phase::Requested
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_finds_what_was_going_on() {
        let idle = Shutdown::new();
        assert_eq!(idle.request(), Found::Idle);
        assert_eq!(idle.request(), Found::Already);

        let running = Shutdown::new();
        assert!(running.begin_run());
        assert_eq!(running.request(), Found::Running);
    }

    #[test]
    fn nothing_starts_after_a_request() {
        let shutdown = Shutdown::new();
        assert!(shutdown.begin_run());
        shutdown.end_run();
        shutdown.request();
        assert!(!shutdown.begin_run());
        assert!(shutdown.requested());
    }

    #[test]
    fn the_end_of_a_start_does_not_withdraw_a_request() {
        let shutdown = Shutdown::new();
        assert!(shutdown.begin_run());
        shutdown.request();
        shutdown.end_run();
        assert!(shutdown.requested());
    }

    #[test]
    fn a_pause_ends_at_a_request() {
        let shutdown = std::sync::Arc::new(Shutdown::new());
        assert!(!shutdown.pause(Duration::from_millis(5)));
        let waiting = {
            let shutdown = shutdown.clone();
            std::thread::spawn(move || shutdown.pause(Duration::from_secs(60)))
        };
        std::thread::sleep(Duration::from_millis(20));
        shutdown.request();
        assert!(waiting.join().unwrap());
    }
}
