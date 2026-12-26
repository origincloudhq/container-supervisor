//! The sidecars against a runtime of fakes: each start runs until the test or
//! a signal ends it, and everything that happens is logged in order.

use std::collections::BTreeSet;
use std::sync::Condvar;

use super::*;

#[derive(Default)]
struct World {
    log: Vec<String>,
    /// The running sidecars' exit codes, once they are to exit.
    exits: Vec<Option<u32>>,
    running: BTreeSet<usize>,
    /// Sidecars whose image cannot be pulled.
    no_image: BTreeSet<usize>,
    /// Sidecars that ignore `SIGTERM`.
    stubborn: BTreeSet<usize>,
    /// Failures of [`SidecarRuntime::image`] still to come.
    image_errors: usize,
}

#[derive(Clone)]
struct Fake(Arc<(Mutex<World>, Condvar)>);

impl Fake {
    fn new(count: usize) -> Fake {
        let world = World {
            exits: vec![None; count],
            ..World::default()
        };
        Fake(Arc::new((Mutex::new(world), Condvar::new())))
    }

    fn change<T>(&self, change: impl FnOnce(&mut World) -> T) -> T {
        let out = change(&mut lock(&self.0.0));
        self.0.1.notify_all();
        out
    }

    fn log(&self, what: impl Into<String>) {
        let what = what.into();
        self.change(|world| world.log.push(what));
    }

    fn events(&self) -> Vec<String> {
        self.change(|world| world.log.clone())
    }

    /// Waits until `done` of the world holds.
    fn wait(&self, what: &str, done: impl Fn(&World) -> bool) {
        let (world, timeout) = self
            .0
            .1
            .wait_timeout_while(lock(&self.0.0), Duration::from_secs(20), |w| !done(w))
            .unwrap();
        assert!(!timeout.timed_out(), "no {what}: {:?}", world.log);
    }

    fn wait_for(&self, event: &str, times: usize) {
        self.wait(event, |w| {
            w.log.iter().filter(|e| *e == event).count() >= times
        });
    }

    fn exit(&self, index: usize, code: u32) {
        self.change(|world| world.exits[index] = Some(code));
    }

    fn sidecars(&self, grace: Duration, console: &Console) -> Sidecars<Fake> {
        let names = ["first", "second", "third"];
        let count = self.change(|world| world.exits.len());
        let names = names[..count].iter().map(|n| n.to_string()).collect();
        Sidecars::new(self.clone(), names, grace, console.clone())
    }
}

impl SidecarRuntime for Fake {
    type Image = ();

    fn image(&self, index: usize, _: &Console) -> Result<(), RunError> {
        let failed = self.change(|world| {
            let failed = world.image_errors > 0;
            world.image_errors = world.image_errors.saturating_sub(1);
            failed
        });
        if failed {
            return Err(RunError::new("no runtime"));
        }
        self.log(format!("pull {index}"));
        // As `ensure_image` does, not returning before the image is there.
        self.wait("image", |w| !w.no_image.contains(&index));
        Ok(())
    }

    fn run(
        &self,
        index: usize,
        _: &(),
        _: &Shutdown,
        _: &Console,
        started: &dyn Fn(),
    ) -> Result<u32, RunError> {
        self.change(|world| {
            world.running.insert(index);
            world.log.push(format!("start {index}"));
        });
        started();
        self.wait("exit", |w| w.exits[index].is_some());
        Ok(self.change(|world| {
            world.running.remove(&index);
            world.log.push(format!("exit {index}"));
            world.exits[index].take().unwrap()
        }))
    }

    fn task(&self, index: usize) -> Result<Box<dyn Task>, RunError> {
        Ok(Box::new(FakeTask(self.clone(), index)))
    }
}

struct FakeTask(Fake, usize);

impl Task for FakeTask {
    fn terminate(&self) -> Result<(), RunError> {
        let index = self.1;
        self.0.log(format!("term {index}"));
        self.0.change(|world| {
            if !world.stubborn.contains(&index) {
                world.exits[index] = Some(143);
            }
        });
        Ok(())
    }
    fn running(&self) -> Result<bool, RunError> {
        Ok(self.0.change(|world| world.running.contains(&self.1)))
    }
    fn kill(&self) -> Result<(), RunError> {
        self.0.log(format!("kill {}", self.1));
        self.0.exit(self.1, 137);
        Ok(())
    }
}

fn text(console: &Console) -> String {
    let mut out = Vec::new();
    console.drain_into(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

const LONG: Duration = Duration::from_secs(10);

#[test]
fn two_sidecars_start_in_order_and_stop_in_reverse() {
    let fake = Fake::new(2);
    let console = Console::new(1 << 16);
    let sidecars = fake.sidecars(LONG, &console);
    assert!(sidecars.start(&Shutdown::new()));
    assert_eq!(fake.events(), ["pull 0", "start 0", "pull 1", "start 1"]);

    assert!(sidecars.stop());
    assert_eq!(fake.events()[4..], ["term 1", "exit 1", "term 0", "exit 0"]);
    // Once is enough, and nothing starts afterwards.
    assert!(sidecars.stop());
    assert!(!sidecars.start(&Shutdown::new()));
    assert_eq!(fake.events().len(), 8);
    let text = text(&console);
    assert!(
        text.contains("sidecar second: the container is stopped\n"),
        "{text}"
    );
}

#[test]
fn without_sidecars_there_is_nothing_to_start_or_stop() {
    let fake = Fake::new(0);
    let console = Console::new(1 << 16);
    let sidecars = fake.sidecars(LONG, &console);
    assert!(sidecars.start(&Shutdown::new()));
    assert!(!sidecars.stop());
    assert!(fake.events().is_empty());
    assert_eq!(text(&console), "");
}

#[test]
fn a_sidecar_that_exits_is_restarted_alone_whatever_its_code() {
    let fake = Fake::new(2);
    let console = Console::new(1 << 16);
    let sidecars = fake.sidecars(LONG, &console);
    assert!(sidecars.start(&Shutdown::new()));
    for (times, code) in [(2, 0), (3, 1)] {
        fake.exit(0, code);
        fake.wait_for("start 0", times);
    }
    let events = fake.events();
    assert_eq!(events.iter().filter(|e| *e == "start 1").count(), 1);
    assert!(!events.iter().any(|e| e.starts_with("term")), "{events:?}");
    sidecars.stop();
    let text = text(&console);
    assert!(
        text.contains("sidecar first: restart policy ALWAYS: restart 2 of the container in 2 s"),
        "{text}"
    );
}

#[test]
fn an_image_that_cannot_be_pulled_holds_back_what_comes_after_it() {
    let fake = Fake::new(3);
    fake.change(|world| world.no_image.insert(1));
    let console = Console::new(1 << 16);
    let sidecars = Arc::new(fake.sidecars(LONG, &console));
    let main = Arc::new(Shutdown::new());
    let starting = {
        let (sidecars, main) = (sidecars.clone(), main.clone());
        thread::spawn(move || sidecars.start(&main))
    };
    fake.wait_for("pull 1", 1);
    // The first one is kept running meanwhile.
    fake.exit(0, 1);
    fake.wait_for("start 0", 2);
    assert!(!starting.is_finished());
    assert!(!fake.events().contains(&"pull 2".to_string()));

    fake.change(|world| world.no_image.clear());
    assert!(starting.join().unwrap());
    let events = fake.events();
    let at = |event| events.iter().position(|e| e == event).unwrap();
    assert!(at("start 1") < at("pull 2") && at("pull 2") < at("start 2"));
    sidecars.stop();
}

#[test]
fn a_shutdown_ends_the_wait_for_a_sidecar_that_does_not_start() {
    let fake = Fake::new(2);
    fake.change(|world| world.no_image.insert(1));
    let console = Console::new(1 << 16);
    let sidecars = Arc::new(fake.sidecars(LONG, &console));
    let main = Arc::new(Shutdown::new());
    let starting = {
        let (sidecars, main) = (sidecars.clone(), main.clone());
        thread::spawn(move || sidecars.start(&main))
    };
    fake.wait_for("pull 1", 1);
    main.request();
    assert!(!starting.join().unwrap());
    sidecars.stop();
    assert_eq!(fake.events()[3..], ["term 0", "exit 0"]);
    // The pull that ends after the stop starts nothing.
    fake.change(|world| world.no_image.clear());
    thread::sleep(Duration::from_millis(100));
    assert!(!fake.events().contains(&"start 1".to_string()));
}

#[test]
fn an_error_getting_the_image_is_retried() {
    let fake = Fake::new(1);
    fake.change(|world| world.image_errors = 1);
    let console = Console::new(1 << 16);
    let sidecars = fake.sidecars(LONG, &console);
    assert!(sidecars.start(&Shutdown::new()));
    sidecars.stop();
    let text = text(&console);
    assert!(
        text.contains("sidecar first: cannot get the image: no runtime"),
        "{text}"
    );
}

#[test]
fn the_grace_period_is_shared_and_what_is_left_is_killed() {
    let fake = Fake::new(3);
    fake.change(|world| world.stubborn.extend([0, 1, 2]));
    let console = Console::new(1 << 16);
    let grace = Duration::from_millis(300);
    let sidecars = fake.sidecars(grace, &console);
    assert!(sidecars.start(&Shutdown::new()));
    let before = Instant::now();
    sidecars.stop();
    // Once, not once per sidecar that ignores `SIGTERM`.
    assert!(before.elapsed() >= grace && before.elapsed() < 2 * grace);
    assert_eq!(
        fake.events()[6..],
        [
            "term 2", "kill 2", "exit 2", "term 1", "kill 1", "exit 1", "term 0", "kill 0",
            "exit 0"
        ]
    );
}

#[test]
fn the_sidecars_are_stopped_before_the_instance_is_powered_off() {
    struct Power(Fake);
    impl PowerOff for Power {
        fn power_off(&self) -> io::Result<()> {
            self.0.log("power off");
            Ok(())
        }
    }
    let fake = Fake::new(1);
    let console = Console::new(1 << 16);
    let sidecars = fake.sidecars(LONG, &console);
    assert!(sidecars.start(&Shutdown::new()));
    PowerOffAfter(&sidecars, Power(fake.clone()))
        .power_off()
        .unwrap();
    assert_eq!(fake.events()[2..], ["term 0", "exit 0", "power off"]);
}
