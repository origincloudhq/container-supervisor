//! The sidecars: containers that run beside the main one, for as long as it
//! does, as Kubernetes' init containers with `restartPolicy: Always` do.
//!
//! Each has a thread of its own that fetches its image and then keeps it
//! running with [`supervise`], restarted on every exit with the main
//! container's delays. [`Sidecars::start`] starts them in the list's order,
//! each once the one before it runs. [`Sidecars::stop`], called once the main
//! container is gone, stops them in reverse order; until a sidecar's turn it
//! is still restarted.
//!
//! What a sidecar is in containerd is behind [`SidecarRuntime`]
//! ([`platform`]).

pub mod platform;

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::backoff::Backoff;
use crate::clock::SystemClock;
use crate::config::model::RestartPolicy;
use crate::console::Console;
use crate::run::RunError;
use crate::run::stop::Task;
use crate::supervise::{Lifecycle, PowerOff, Shutdown, supervise};

/// How long all sidecars together have to stop after `SIGTERM`.
pub const GRACE: Duration = Duration::from_secs(15);

/// How long the killed have to be gone, all together.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// How often a task that should be gone is killed again: one that was being
/// made when it was killed starts afterwards.
const POLL: Duration = Duration::from_millis(200);

/// The sidecars in containerd, by their index in the block's list.
pub trait SidecarRuntime: Send + Sync + 'static {
    /// What a sidecar is started from.
    type Image: Send;

    /// The sidecar's image, pulled; a pull that fails is retried here. An
    /// error is retried too.
    fn image(&self, index: usize, console: &Console) -> Result<Self::Image, RunError>;

    /// One start of the sidecar, up to its exit. Calls `started` once its
    /// process runs.
    fn run(
        &self,
        index: usize,
        image: &Self::Image,
        stop: &Shutdown,
        console: &Console,
        started: &dyn Fn(),
    ) -> Result<u32, RunError>;

    /// The sidecar's task, to signal it.
    fn task(&self, index: usize) -> Result<Box<dyn Task>, RunError>;
}

#[derive(Default)]
struct State {
    /// [`Sidecars::stop`] was called: no sidecar is started any more.
    stopped: bool,
    /// Of the sidecars with a thread, in the list's order.
    lives: Vec<Arc<Shutdown>>,
}

pub struct Sidecars<R> {
    runtime: Arc<R>,
    names: Vec<String>,
    grace: Duration,
    console: Console,
    state: Mutex<State>,
    /// Held while stopping: a second caller returns once they are stopped.
    stopping: Mutex<()>,
    any: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl<R: SidecarRuntime> Sidecars<R> {
    pub fn new(runtime: R, names: Vec<String>, grace: Duration, console: Console) -> Self {
        Sidecars {
            runtime: Arc::new(runtime),
            names,
            grace,
            console,
            state: Mutex::default(),
            stopping: Mutex::default(),
            any: AtomicBool::new(false),
        }
    }

    /// Starts the sidecars in order and returns once the last one runs, `true`,
    /// or once `main` is to shut down or the sidecars are stopped, `false`.
    pub fn start(&self, main: &Shutdown) -> bool {
        for (index, name) in self.names.iter().enumerate() {
            let (sender, running) = channel();
            {
                let mut state = lock(&self.state);
                if state.stopped || main.requested() {
                    return false;
                }
                let life = Arc::new(Shutdown::new());
                state.lives.push(life.clone());
                self.any.store(true, Ordering::SeqCst);
                let (runtime, console) = (self.runtime.clone(), self.console.named(name));
                thread::spawn(move || {
                    keep_running(&*runtime, index, &life, &console, &|| {
                        // Heard at the first start only.
                        let _ = sender.send(());
                    })
                });
            }
            loop {
                if main.requested() {
                    return false;
                }
                match running.recv_timeout(Duration::from_millis(100)) {
                    Ok(()) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                    // The thread ended without a start: it was stopped.
                    Err(RecvTimeoutError::Disconnected) => return false,
                }
            }
        }
        !main.requested()
    }

    /// Stops the sidecars in reverse order: `SIGTERM` to one, the next once it
    /// is gone, and `SIGKILL` for all that are left when the grace period,
    /// which they share, is over. Returns once they are stopped. `true` if
    /// there was a sidecar to stop, now or before.
    pub fn stop(&self) -> bool {
        let _one = lock(&self.stopping);
        let lives = {
            let mut state = lock(&self.state);
            state.stopped = true;
            std::mem::take(&mut state.lives)
        };
        if !lives.is_empty() {
            self.console.supervisor(&format!(
                "stopping the sidecars in reverse order with SIGTERM, SIGKILL after {} s \
                 for all of them",
                self.grace.as_secs()
            ));
        }
        let deadline = Instant::now() + self.grace;
        for (index, life) in lives.iter().enumerate().rev() {
            life.request();
            // Between two starts, or still pulling: nothing to signal.
            if !life.wait_idle(Duration::ZERO) {
                self.stop_one(index, life, deadline);
            }
        }
        self.any.load(Ordering::SeqCst)
    }

    fn stop_one(&self, index: usize, life: &Shutdown, deadline: Instant) {
        let console = self.console.named(&self.names[index]);
        let task = match self.runtime.task(index) {
            Ok(task) => task,
            Err(error) => {
                console.supervisor(&format!("cannot stop the container: {error}"));
                return;
            }
        };
        if let Err(error) = task.terminate() {
            console.supervisor(&format!("cannot send SIGTERM to the container: {error}"));
        }
        if life.wait_idle(deadline.saturating_duration_since(Instant::now())) {
            return;
        }
        console.supervisor("the container did not stop in time: sending SIGKILL");
        loop {
            if let Err(error) = task.kill() {
                console.supervisor(&format!("cannot send SIGKILL to the container: {error}"));
            }
            if life.wait_idle(POLL) || Instant::now() >= deadline + KILL_WAIT {
                return;
            }
        }
    }
}

/// A sidecar's thread: its image, then its container until it is stopped.
fn keep_running<R: SidecarRuntime>(
    runtime: &R,
    index: usize,
    life: &Shutdown,
    console: &Console,
    started: &dyn Fn(),
) {
    let mut backoff = Backoff::standard();
    let image = loop {
        if life.requested() {
            return;
        }
        match runtime.image(index, console) {
            Ok(image) => break image,
            Err(error) => {
                let delay = backoff.next_delay();
                console.supervisor(&format!(
                    "cannot get the image: {error}; trying again in {} s",
                    delay.as_secs()
                ));
                if life.pause(delay) {
                    return;
                }
            }
        }
    };
    supervise(
        RestartPolicy::Always,
        || runtime.run(index, &image, life, console, started),
        &SystemClock::new(),
        &SidecarLife(life),
        &NoPowerOff,
        console,
    );
}

/// A sidecar's [`Shutdown`], which is its own stop and not the OS's.
struct SidecarLife<'a>(&'a Shutdown);

impl Lifecycle for SidecarLife<'_> {
    fn begin_run(&self) -> bool {
        self.0.begin_run()
    }
    fn end_run(&self) {
        self.0.end_run()
    }
    fn requested(&self) -> bool {
        self.0.requested()
    }
    fn pause(&self, duration: Duration) -> bool {
        self.0.pause(duration)
    }
    fn stopped(&self) -> &'static str {
        "the container is stopped"
    }
    fn not_restarted(&self) -> &'static str {
        "the container is not restarted"
    }
}

/// `ALWAYS` never powers off.
struct NoPowerOff;

impl PowerOff for NoPowerOff {
    fn power_off(&self) -> io::Result<()> {
        Err(io::Error::other(
            "a sidecar does not power the instance off",
        ))
    }
}

/// The main container's [`PowerOff`]: the sidecars are stopped first.
pub struct PowerOffAfter<'a, R, P>(pub &'a Sidecars<R>, pub P);

impl<R: SidecarRuntime, P: PowerOff> PowerOff for PowerOffAfter<'_, R, P> {
    fn power_off(&self) -> io::Result<()> {
        self.0.stop();
        self.1.power_off()
    }
}

#[cfg(test)]
mod tests;
