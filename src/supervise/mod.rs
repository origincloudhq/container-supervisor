//! Keeping the container running as its restart policy says, and stopping it
//! when the OS shuts down.
//!
//! [`supervise`] starts the container through the function it is given,
//! looks at how it ended, and then either waits out a backoff delay and
//! starts it again, or powers the instance off:
//!
//! | policy       | exit 0   | exit ≠ 0 |
//! |--------------|----------|----------|
//! | `ALWAYS`     | restart  | restart  |
//! | `ON_FAILURE` | power off| restart  |
//! | `NEVER`      | power off| power off|
//!
//! The delays double from one second to five minutes and start over once the
//! container has run for ten minutes. A start that fails (containerd cannot
//! be reached, the snapshot cannot be made) is retried with the same delays
//! whatever the policy: the container did not run, so there is no exit to
//! decide on.
//!
//! The OS shutting down arrives as `SIGTERM` ([`signal`]); [`Shutdown`] tells
//! the loop to end, and [`crate::run::stop`] stops the container.

pub mod shutdown;
pub mod signal;

use std::io;
use std::process::Command;
use std::time::Duration;

use crate::backoff::Backoff;
use crate::clock::Clock;
use crate::config::model::RestartPolicy;
use crate::console::Console;
use crate::run::RunError;
pub use shutdown::{Found, Shutdown};

/// A container that ran this long was healthy: its next restart starts the
/// backoff over.
pub const HEALTHY_AFTER: Duration = Duration::from_secs(10 * 60);

/// What follows the container's exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Restart,
    PowerOff,
}

/// What `policy` makes of an exit with `code`.
pub fn decide(policy: RestartPolicy, code: u32) -> Decision {
    match (policy, code) {
        (RestartPolicy::Always, _) => Decision::Restart,
        (RestartPolicy::OnFailure, 0) => Decision::PowerOff,
        (RestartPolicy::OnFailure, _) => Decision::Restart,
        (RestartPolicy::Never, _) => Decision::PowerOff,
    }
}

/// The shutdown the loop reacts to, and the sleeping it does while it waits.
pub trait Lifecycle {
    /// Marks a start as under way; `false` if the OS is shutting down.
    fn begin_run(&self) -> bool;
    /// The start is over.
    fn end_run(&self);
    fn requested(&self) -> bool;
    /// Waits `duration`, or until the OS shuts down. `true` if it did.
    fn pause(&self, duration: Duration) -> bool;
    /// What is said when a start ends because of the shutdown.
    fn stopped(&self) -> &'static str {
        "the container is stopped; the supervisor ends"
    }
    /// What is said when the shutdown ends a delay.
    fn not_restarted(&self) -> &'static str {
        "the OS is shutting down; the container is not restarted"
    }
}

impl Lifecycle for Shutdown {
    fn begin_run(&self) -> bool {
        Shutdown::begin_run(self)
    }
    fn end_run(&self) {
        Shutdown::end_run(self)
    }
    fn requested(&self) -> bool {
        Shutdown::requested(self)
    }
    fn pause(&self, duration: Duration) -> bool {
        Shutdown::pause(self, duration)
    }
}

/// Powers the instance off.
pub trait PowerOff {
    fn power_off(&self) -> io::Result<()>;
}

/// `poweroff`: systemd stops the services, this one with a `SIGTERM`, and
/// powers the machine off.
pub struct SystemPowerOff;

impl PowerOff for SystemPowerOff {
    fn power_off(&self) -> io::Result<()> {
        let status = Command::new("poweroff").status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("poweroff failed: {status}")))
        }
    }
}

/// Runs and restarts the container until the OS shuts down, or until the
/// policy says the instance is done and it is powered off. `start` is one
/// start of the container up to its exit, and answers the exit code.
pub fn supervise(
    policy: RestartPolicy,
    mut start: impl FnMut() -> Result<u32, RunError>,
    clock: &impl Clock,
    life: &impl Lifecycle,
    power: &impl PowerOff,
    console: &Console,
) {
    let mut backoff = Backoff::standard();
    let mut restarts = 0u32;
    loop {
        if !life.begin_run() {
            return;
        }
        let started = clock.now();
        let result = start();
        life.end_run();
        let ran = clock.now().saturating_sub(started);

        if life.requested() {
            console.supervisor(life.stopped());
            return;
        }
        if ran >= HEALTHY_AFTER {
            backoff.reset();
        }

        match result {
            Ok(code) => {
                // The start wrote the exit to the console.
                if decide(policy, code) == Decision::PowerOff {
                    console.supervisor(&format!(
                        "restart policy {}: the container exited with code {code}, \
                         which it does not restart; powering off the instance",
                        policy.as_str()
                    ));
                    power_off(power, life, &mut backoff, console);
                    return;
                }
            }
            Err(error) => console.supervisor(&format!("cannot run the container: {error}")),
        }

        let delay = backoff.next_delay();
        restarts += 1;
        console.supervisor(&format!(
            "restart policy {}: restart {restarts} of the container in {} s",
            policy.as_str(),
            delay.as_secs()
        ));
        if life.pause(delay) {
            console.supervisor(life.not_restarted());
            return;
        }
    }
}

/// Asks for the power-off until it is accepted, then waits for the OS to
/// stop this service.
fn power_off(
    power: &impl PowerOff,
    life: &impl Lifecycle,
    backoff: &mut Backoff,
    console: &Console,
) {
    loop {
        match power.power_off() {
            Ok(()) => break,
            Err(error) => {
                let delay = backoff.next_delay();
                console.supervisor(&format!(
                    "cannot power off: {error}; trying again in {} s",
                    delay.as_secs()
                ));
                if life.pause(delay) {
                    return;
                }
            }
        }
    }
    // Exiting would only have the service started again.
    while !life.pause(Duration::from_secs(3600)) {}
}

#[cfg(test)]
mod tests;
