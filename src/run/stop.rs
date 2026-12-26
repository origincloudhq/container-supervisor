//! Stopping the container when the OS shuts down: `SIGTERM`, a grace
//! period, then `SIGKILL`.

use std::path::Path;
use std::time::Duration;

use super::CONTAINER_ID;
use super::RunError;
use super::containerd::Containerd;
use crate::clock::Clock;
use crate::console::Console;

/// How long the container has to stop after `SIGTERM`.
pub const GRACE: Duration = Duration::from_secs(30);

/// How often the task is looked at while the grace period runs.
const POLL: Duration = Duration::from_millis(200);

/// The container's task, as far as stopping it goes.
pub trait Task {
    /// Sends `SIGTERM` to the container's init process.
    fn terminate(&self) -> Result<(), RunError>;
    /// Whether the task still runs.
    fn running(&self) -> Result<bool, RunError>;
    /// Sends `SIGKILL` to every process of the container.
    fn kill(&self) -> Result<(), RunError>;
}

/// `SIGTERM`, then `SIGKILL` if the task still runs after `grace`. Returns
/// once the task is gone or the kill is sent; whoever waits for the task sees
/// its exit.
pub fn stop(task: &impl Task, grace: Duration, clock: &impl Clock, console: &Console) {
    console.supervisor(&format!(
        "the OS is shutting down: stopping the container with SIGTERM, SIGKILL after {} s",
        grace.as_secs()
    ));
    if let Err(error) = task.terminate() {
        console.supervisor(&format!("cannot send SIGTERM to the container: {error}"));
    }
    let started = clock.now();
    loop {
        match task.running() {
            Ok(false) => {
                console.supervisor("the container has stopped");
                return;
            }
            Ok(true) => {}
            Err(error) => console.supervisor(&format!("cannot look at the container: {error}")),
        }
        if clock.now().saturating_sub(started) >= grace {
            break;
        }
        clock.sleep(POLL);
    }
    console.supervisor(&format!(
        "the container did not stop within {} s: sending SIGKILL",
        grace.as_secs()
    ));
    if let Err(error) = task.kill() {
        console.supervisor(&format!("cannot send SIGKILL to the container: {error}"));
    }
}

/// The task of one container in containerd, on a runtime of its own so that it
/// can be stopped from any thread while another one waits for it.
pub struct ContainerdTask {
    runtime: tokio::runtime::Runtime,
    containerd: Containerd,
    id: String,
}

impl ContainerdTask {
    pub fn connect(socket: &Path, id: &str) -> Result<Self, RunError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(RunError::other)?;
        let containerd = runtime.block_on(Containerd::connect(socket))?;
        Ok(ContainerdTask {
            runtime,
            containerd,
            id: id.to_string(),
        })
    }
}

impl Task for ContainerdTask {
    fn terminate(&self) -> Result<(), RunError> {
        self.runtime.block_on(
            self.containerd
                .signal_task(&self.id, libc::SIGTERM as u32, false),
        )
    }

    fn running(&self) -> Result<bool, RunError> {
        self.runtime
            .block_on(self.containerd.task_running(&self.id))
    }

    fn kill(&self) -> Result<(), RunError> {
        self.runtime.block_on(
            self.containerd
                .signal_task(&self.id, libc::SIGKILL as u32, true),
        )
    }
}

/// Stops the main container through containerd's socket. Blocks until the
/// sequence is done.
pub fn stop_container(socket: &Path, clock: &impl Clock, console: &Console) {
    match ContainerdTask::connect(socket, CONTAINER_ID) {
        Ok(task) => stop(&task, GRACE, clock, console),
        Err(error) => console.supervisor(&format!("cannot stop the container: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct FakeClock {
        now: Cell<Duration>,
    }

    impl Clock for FakeClock {
        fn now(&self) -> Duration {
            self.now.get()
        }
        fn sleep(&self, duration: Duration) {
            self.now.set(self.now.get() + duration);
        }
    }

    /// A task that stops `after` the SIGTERM, or never.
    struct FakeTask<'a> {
        clock: &'a FakeClock,
        stops_after: Option<Duration>,
        calls: RefCell<Vec<(&'static str, Duration)>>,
        termed_at: Cell<Option<Duration>>,
        killed: Cell<bool>,
    }

    impl<'a> FakeTask<'a> {
        fn new(clock: &'a FakeClock, stops_after: Option<Duration>) -> Self {
            FakeTask {
                clock,
                stops_after,
                calls: RefCell::default(),
                termed_at: Cell::new(None),
                killed: Cell::new(false),
            }
        }
    }

    impl Task for FakeTask<'_> {
        fn terminate(&self) -> Result<(), RunError> {
            self.calls.borrow_mut().push(("term", self.clock.now()));
            self.termed_at.set(Some(self.clock.now()));
            Ok(())
        }
        fn running(&self) -> Result<bool, RunError> {
            if self.killed.get() {
                return Ok(false);
            }
            let termed = self.termed_at.get().expect("SIGTERM comes first");
            Ok(match self.stops_after {
                Some(after) => self.clock.now() < termed + after,
                None => true,
            })
        }
        fn kill(&self) -> Result<(), RunError> {
            self.calls.borrow_mut().push(("kill", self.clock.now()));
            self.killed.set(true);
            Ok(())
        }
    }

    fn console_text(console: &Console) -> String {
        let mut out = Vec::new();
        console.drain_into(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_container_that_stops_on_sigterm_is_not_killed() {
        let clock = FakeClock::default();
        let task = FakeTask::new(&clock, Some(Duration::from_secs(3)));
        let console = Console::new(4096);
        stop(&task, GRACE, &clock, &console);
        let calls: Vec<_> = task.calls.borrow().iter().map(|call| call.0).collect();
        assert_eq!(calls, ["term"]);
        assert!(clock.now() < Duration::from_secs(4));
        assert!(console_text(&console).contains("the container has stopped"));
    }

    #[test]
    fn a_container_that_ignores_sigterm_is_killed_after_the_grace_period() {
        let clock = FakeClock::default();
        let task = FakeTask::new(&clock, None);
        let console = Console::new(4096);
        stop(&task, GRACE, &clock, &console);
        let calls = task.calls.borrow().clone();
        assert_eq!(
            calls,
            [("term", Duration::ZERO), ("kill", Duration::from_secs(30))]
        );
        assert!(console_text(&console).contains("sending SIGKILL"));
    }

    #[test]
    fn a_container_that_stops_just_in_time_is_not_killed() {
        let clock = FakeClock::default();
        let task = FakeTask::new(&clock, Some(Duration::from_secs(29)));
        let console = Console::new(4096);
        stop(&task, GRACE, &clock, &console);
        assert!(!task.killed.get());
    }
}
