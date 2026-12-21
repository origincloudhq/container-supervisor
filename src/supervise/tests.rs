use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::time::Duration;

use super::*;

/// A clock and a shutdown in one, so that a pause moves time.
#[derive(Default)]
struct World {
    now: Cell<Duration>,
    pauses: RefCell<Vec<Duration>>,
    /// The OS shuts down during this pause (counted from 1), if ever.
    shutdown_in_pause: Cell<Option<usize>>,
    shutdown: Cell<bool>,
    begun: Cell<usize>,
    powered_off: Cell<usize>,
    power_failures: Cell<usize>,
}

impl Clock for World {
    fn now(&self) -> Duration {
        self.now.get()
    }
    fn sleep(&self, duration: Duration) {
        self.now.set(self.now.get() + duration);
    }
}

impl Lifecycle for World {
    fn begin_run(&self) -> bool {
        if self.shutdown.get() {
            return false;
        }
        self.begun.set(self.begun.get() + 1);
        true
    }
    fn end_run(&self) {}
    fn requested(&self) -> bool {
        self.shutdown.get()
    }
    fn pause(&self, duration: Duration) -> bool {
        self.pauses.borrow_mut().push(duration);
        if self.shutdown.get() {
            return true;
        }
        if self.shutdown_in_pause.get() == Some(self.pauses.borrow().len()) {
            self.shutdown.set(true);
            return true;
        }
        self.now.set(self.now.get() + duration);
        // A power-off waits for the OS for good: end it.
        self.powered_off.get() > 0
    }
}

impl PowerOff for World {
    fn power_off(&self) -> io::Result<()> {
        if self.power_failures.get() > 0 {
            self.power_failures.set(self.power_failures.get() - 1);
            return Err(io::Error::other("busy"));
        }
        self.powered_off.set(self.powered_off.get() + 1);
        Ok(())
    }
}

type Start = (Result<u32, &'static str>, Duration);

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// Runs the loop against scripted starts, each lasting the given time.
fn run(policy: RestartPolicy, world: &World, script: Vec<Start>) -> (String, usize) {
    let console = Console::new(64 * 1024);
    let mut script: VecDeque<Start> = script.into();
    let mut starts = 0;
    supervise(
        policy,
        || {
            starts += 1;
            let (result, lasted) = script.pop_front().expect("no start left in the script");
            world.now.set(world.now.get() + lasted);
            result.map_err(RunError::new)
        },
        world,
        world,
        world,
        &console,
    );
    let mut out = Vec::new();
    console.drain_into(&mut out).unwrap();
    (String::from_utf8(out).unwrap(), starts)
}

fn delays(world: &World) -> Vec<u64> {
    world
        .pauses
        .borrow()
        .iter()
        .map(Duration::as_secs)
        .collect()
}

#[test]
fn the_decision_per_policy_and_exit_code() {
    use Decision::{PowerOff, Restart};
    let table = [
        (RestartPolicy::Always, 0, Restart),
        (RestartPolicy::Always, 1, Restart),
        (RestartPolicy::Always, 137, Restart),
        (RestartPolicy::OnFailure, 0, PowerOff),
        (RestartPolicy::OnFailure, 1, Restart),
        (RestartPolicy::OnFailure, 137, Restart),
        (RestartPolicy::Never, 0, PowerOff),
        (RestartPolicy::Never, 1, PowerOff),
        (RestartPolicy::Never, 137, PowerOff),
    ];
    for (policy, code, decision) in table {
        assert_eq!(decide(policy, code), decision, "{policy:?} on exit {code}");
    }
}

#[test]
fn always_restarts_on_any_exit_with_a_growing_delay() {
    let world = World::default();
    world.shutdown_in_pause.set(Some(5));
    let script = (0..5).map(|n| (Ok(n % 2), secs(1))).collect::<Vec<Start>>();
    let (console, starts) = run(RestartPolicy::Always, &world, script);
    assert_eq!(starts, 5);
    assert_eq!(delays(&world), [1, 2, 4, 8, 16]);
    assert_eq!(world.powered_off.get(), 0);
    assert!(console.contains("restart policy ALWAYS: restart 1 of the container in 1 s"));
    assert!(console.contains("restart 4 of the container in 8 s"));
}

#[test]
fn on_failure_restarts_on_a_non_zero_exit_and_powers_off_on_zero() {
    let world = World::default();
    let script = vec![(Ok(2), secs(1)), (Ok(1), secs(1)), (Ok(0), secs(1))];
    let (console, starts) = run(RestartPolicy::OnFailure, &world, script);
    assert_eq!(starts, 3);
    assert_eq!(world.powered_off.get(), 1);
    assert_eq!(delays(&world)[..2], [1, 2]);
    assert!(console.contains(
        "restart policy ON_FAILURE: the container exited with code 0, \
         which it does not restart; powering off the instance"
    ));
}

#[test]
fn never_powers_off_after_the_first_exit_and_says_why() {
    for code in [0, 3] {
        let world = World::default();
        let (console, starts) = run(RestartPolicy::Never, &world, vec![(Ok(code), secs(5))]);
        assert_eq!(starts, 1);
        assert_eq!(world.powered_off.get(), 1);
        assert!(console.contains(&format!(
            "restart policy NEVER: the container exited with code {code}"
        )));
        assert!(console.contains("powering off the instance"));
    }
}

#[test]
fn the_supervisor_waits_for_the_os_after_the_power_off() {
    let world = World::default();
    run(RestartPolicy::Never, &world, vec![(Ok(0), secs(1))]);
    // The one pause is the wait for the OS to stop the service.
    assert_eq!(delays(&world), [3600]);
}

#[test]
fn a_refused_power_off_is_asked_again_with_a_backoff() {
    let world = World::default();
    world.power_failures.set(2);
    let (console, _) = run(RestartPolicy::Never, &world, vec![(Ok(0), secs(1))]);
    assert_eq!(world.powered_off.get(), 1);
    assert_eq!(delays(&world), [1, 2, 3600]);
    assert!(console.contains("cannot power off: busy; trying again in 1 s"));
}

#[test]
fn the_backoff_is_capped_at_five_minutes() {
    let world = World::default();
    world.shutdown_in_pause.set(Some(12));
    let script = (0..12).map(|_| (Ok(1), secs(1))).collect();
    run(RestartPolicy::Always, &world, script);
    assert_eq!(
        delays(&world),
        [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300, 300]
    );
}

#[test]
fn a_container_that_ran_ten_minutes_starts_the_backoff_over() {
    let world = World::default();
    world.shutdown_in_pause.set(Some(6));
    let script = vec![
        (Ok(1), secs(1)),
        (Ok(1), secs(1)),
        (Ok(1), secs(1)),
        // Just short of ten minutes: no reset.
        (Ok(1), secs(599)),
        // Ten minutes: reset.
        (Ok(1), secs(600)),
        (Ok(1), secs(1)),
    ];
    run(RestartPolicy::Always, &world, script);
    assert_eq!(delays(&world), [1, 2, 4, 8, 1, 2]);
}

#[test]
fn a_start_that_fails_is_retried_with_the_backoff_whatever_the_policy() {
    for policy in [
        RestartPolicy::Always,
        RestartPolicy::OnFailure,
        RestartPolicy::Never,
    ] {
        let world = World::default();
        // ALWAYS restarts the exit 0; the others power off on it.
        world.shutdown_in_pause.set(Some(3));
        let script = vec![
            (Err("containerd is down"), Duration::ZERO),
            (Err("containerd is down"), Duration::ZERO),
            (Ok(0), secs(1)),
        ];
        let (console, starts) = run(policy, &world, script);
        assert_eq!(starts, 3);
        assert_eq!(delays(&world)[..2], [1, 2]);
        assert!(console.contains("cannot run the container: containerd is down"));
    }
}

#[test]
fn a_shutdown_while_the_container_runs_ends_the_loop_without_a_restart() {
    let world = World::default();
    let console = Console::new(4096);
    let mut starts = 0;
    supervise(
        RestartPolicy::Always,
        || {
            starts += 1;
            // SIGTERM arrives; the container stops with 143 and the start
            // answers its exit.
            world.shutdown.set(true);
            Ok(143)
        },
        &world,
        &world,
        &world,
        &console,
    );
    assert_eq!(starts, 1);
    assert!(world.pauses.borrow().is_empty());
    assert_eq!(world.powered_off.get(), 0);
}

#[test]
fn a_shutdown_during_a_backoff_pause_ends_the_loop_at_once() {
    let world = World::default();
    world.shutdown_in_pause.set(Some(1));
    let (console, starts) = run(RestartPolicy::Always, &world, vec![(Ok(1), secs(1))]);
    assert_eq!(starts, 1);
    assert!(console.contains("the container is not restarted"));
}

#[test]
fn nothing_starts_once_the_os_is_shutting_down() {
    let world = World::default();
    world.shutdown.set(true);
    let (_, starts) = run(RestartPolicy::Always, &world, vec![]);
    assert_eq!(starts, 0);
    assert_eq!(world.begun.get(), 0);
}

#[test]
fn a_shutdown_beats_the_power_off_of_the_policy() {
    // The container was stopped by the shutdown with a non-zero code: NEVER
    // must not ask for a power-off on top of it.
    let world = World::default();
    let console = Console::new(4096);
    supervise(
        RestartPolicy::Never,
        || {
            world.shutdown.set(true);
            Ok(143)
        },
        &world,
        &world,
        &world,
        &console,
    );
    assert_eq!(world.powered_off.get(), 0);
}
