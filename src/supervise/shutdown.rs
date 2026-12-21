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
    phase: Mutex<Phase>,
    changed: Condvar,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self::new()
    }
}

impl Shutdown {
    pub fn new() -> Self {
        Shutdown {
            phase: Mutex::new(Phase::Idle),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Phase> {
        self.phase
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Marks a start as under way. `false` if shutdown was requested: then
    /// nothing may start.
    pub fn begin_run(&self) -> bool {
        let mut phase = self.lock();
        if *phase == Phase::Requested {
            return false;
        }
        *phase = Phase::Running;
        true
    }

    /// The start is over, its task gone.
    pub fn end_run(&self) {
        let mut phase = self.lock();
        if *phase == Phase::Running {
            *phase = Phase::Idle;
        }
    }

    /// Requests shutdown and says what was going on.
    pub fn request(&self) -> Found {
        let mut phase = self.lock();
        let found = match *phase {
            Phase::Idle => Found::Idle,
            Phase::Running => Found::Running,
            Phase::Requested => Found::Already,
        };
        *phase = Phase::Requested;
        drop(phase);
        self.changed.notify_all();
        found
    }

    pub fn requested(&self) -> bool {
        *self.lock() == Phase::Requested
    }

    /// Waits `duration`, or until shutdown is requested. `true` if it was.
    pub fn pause(&self, duration: Duration) -> bool {
        let phase = self.lock();
        let (phase, _) = self
            .changed
            .wait_timeout_while(phase, duration, |phase| *phase != Phase::Requested)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *phase == Phase::Requested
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
