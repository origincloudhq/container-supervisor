use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use super::*;
use crate::config::parse::parse_image_ref;
use crate::console::Timestamps;

struct Fixed;
impl Timestamps for Fixed {
    fn now(&self) -> String {
        "T".into()
    }
}

fn console() -> Console {
    Console::with_timestamps(1024, Box::new(Fixed))
}

fn console_text(console: &Console) -> String {
    let mut out = Vec::new();
    console.drain_into(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[derive(Default)]
struct FakeClock {
    sleeps: RefCell<Vec<Duration>>,
    now: Cell<Duration>,
    /// Panics at this many sleeps, to end a loop that has no end.
    give_up_after: Cell<Option<usize>>,
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        self.now.get()
    }
    fn sleep(&self, duration: Duration) {
        self.sleeps.borrow_mut().push(duration);
        if self.give_up_after.get() == Some(self.sleeps.borrow().len()) {
            panic!("gave up");
        }
        self.now.set(self.now.get() + duration);
    }
}

fn digest(byte: &str) -> String {
    format!("sha256:{}", byte.repeat(32))
}

/// Answers from a script and remembers what it was asked to pull.
struct FakePuller {
    script: VecDeque<Result<String, PullError>>,
    pulled: Vec<String>,
}

impl FakePuller {
    fn new(script: Vec<Result<String, PullError>>) -> Self {
        FakePuller {
            script: script.into(),
            pulled: Vec::new(),
        }
    }
}

impl ImagePuller for FakePuller {
    fn pull(&mut self, reference: &Reference) -> Result<String, PullError> {
        self.pulled.push(reference.to_string());
        self.script.pop_front().expect("more pulls than scripted")
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("origin-image-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

fn image(value: &str) -> ImageRef {
    parse_image_ref(value).unwrap()
}

fn run(
    value: &str,
    puller: &mut FakePuller,
    dir: &PathBuf,
    clock: &FakeClock,
    console: &Console,
) -> PinnedImage {
    ensure_image(
        &image(value),
        puller,
        &DigestRecord::new(dir),
        clock,
        console,
    )
}

#[test]
fn a_digest_is_pulled_as_given_and_nothing_is_recorded() {
    let dir = scratch("digest");
    let (clock, console) = (FakeClock::default(), console());
    let mut puller = FakePuller::new(vec![Ok(digest("ab"))]);
    let pinned = run(
        &format!("ghcr.io/acme/app@{}", digest("ab")),
        &mut puller,
        &dir,
        &clock,
        &console,
    );
    assert_eq!(
        puller.pulled,
        [format!("ghcr.io/acme/app@{}", digest("ab"))]
    );
    assert_eq!(pinned.pinned.digest(), Some(digest("ab").as_str()));
    assert!(!dir.exists());
    assert!(clock.sleeps.borrow().is_empty());
}

#[test]
fn a_tag_is_resolved_recorded_and_then_pulled_by_its_digest() {
    let dir = scratch("tag");
    let (clock, console) = (FakeClock::default(), console());
    let mut puller = FakePuller::new(vec![Ok(digest("ab")), Ok(digest("ab"))]);
    let pinned = run("nginx:1.27", &mut puller, &dir, &clock, &console);
    assert_eq!(
        puller.pulled,
        [
            "docker.io/library/nginx:1.27".to_string(),
            format!("docker.io/library/nginx@{}", digest("ab")),
        ]
    );
    assert_eq!(
        pinned.pinned.to_string(),
        format!("docker.io/library/nginx@{}", digest("ab"))
    );
    assert_eq!(
        DigestRecord::new(&dir)
            .read("docker.io/library/nginx:1.27")
            .unwrap(),
        Recorded::Digest(digest("ab"))
    );
}

#[test]
fn a_later_start_of_the_instance_uses_the_recorded_digest_even_if_the_tag_moved() {
    let dir = scratch("reboot");
    let clock = FakeClock::default();
    // First start: the tag points at "ab".
    let mut first = FakePuller::new(vec![Ok(digest("ab")), Ok(digest("ab"))]);
    run("nginx:1.27", &mut first, &dir, &clock, &console());
    // After a reboot the registry's tag points at "cd"; it is not asked.
    let console = console();
    let mut second = FakePuller::new(vec![Ok(digest("ab"))]);
    let pinned = run("nginx:1.27", &mut second, &dir, &clock, &console);
    assert_eq!(
        second.pulled,
        [format!("docker.io/library/nginx@{}", digest("ab"))]
    );
    assert_eq!(pinned.pinned.digest(), Some(digest("ab").as_str()));
    assert!(console_text(&console).contains("first pull"));
}

#[test]
fn the_console_says_what_runs() {
    let dir = scratch("console");
    let (clock, console) = (FakeClock::default(), console());
    let mut puller = FakePuller::new(vec![Ok(digest("ab")), Ok(digest("ab"))]);
    run("nginx", &mut puller, &dir, &clock, &console);
    let text = console_text(&console);
    assert!(
        text.contains(&format!(
            "image docker.io/library/nginx:latest runs as docker.io/library/nginx@{}",
            digest("ab")
        )),
        "{text}"
    );
}

#[test]
fn a_failed_pull_writes_the_registry_error_and_backs_off() {
    let dir = scratch("retry");
    let (clock, console) = (FakeClock::default(), console());
    let mut puller = FakePuller::new(vec![
        Err(PullError::new(
            "pull access denied, repository does not exist",
        )),
        Err(PullError::new("503 Service Unavailable")),
        Ok(digest("ab")),
        Ok(digest("ab")),
    ]);
    run("acme/app:v1", &mut puller, &dir, &clock, &console);
    assert_eq!(
        *clock.sleeps.borrow(),
        [Duration::from_secs(1), Duration::from_secs(2)]
    );
    let text = console_text(&console);
    assert!(
        text.contains("pull access denied, repository does not exist"),
        "{text}"
    );
    assert!(text.contains("503 Service Unavailable"), "{text}");
}

#[test]
fn the_backoff_is_capped() {
    let dir = scratch("cap");
    let (clock, console) = (FakeClock::default(), console());
    let mut script: Vec<_> = (0..10).map(|_| Err(PullError::new("down"))).collect();
    script.push(Ok(digest("ab")));
    let mut puller = FakePuller::new(script);
    run(
        &format!("acme/app@{}", digest("ab")),
        &mut puller,
        &dir,
        &clock,
        &console,
    );
    let seconds: Vec<u64> = clock
        .sleeps
        .borrow()
        .iter()
        .map(Duration::as_secs)
        .collect();
    assert_eq!(seconds, [1, 2, 4, 8, 16, 32, 64, 128, 256, 300]);
}

#[test]
fn a_failed_pull_of_the_pinned_digest_is_retried_without_resolving_again() {
    let dir = scratch("pinned-retry");
    let (clock, console) = (FakeClock::default(), console());
    let mut puller = FakePuller::new(vec![
        Ok(digest("ab")),
        Err(PullError::new("connection reset")),
        Ok(digest("ab")),
    ]);
    run("acme/app:v1", &mut puller, &dir, &clock, &console);
    assert_eq!(
        puller.pulled,
        [
            "docker.io/acme/app:v1".to_string(),
            format!("docker.io/acme/app@{}", digest("ab")),
            format!("docker.io/acme/app@{}", digest("ab")),
        ]
    );
}

#[test]
fn a_different_digest_than_the_one_asked_for_is_not_accepted() {
    let dir = scratch("mismatch");
    let (clock, console) = (FakeClock::default(), console());
    let mut puller = FakePuller::new(vec![Ok(digest("cd")), Ok(digest("ab"))]);
    run(
        &format!("acme/app@{}", digest("ab")),
        &mut puller,
        &dir,
        &clock,
        &console,
    );
    assert_eq!(clock.sleeps.borrow().len(), 1);
    assert!(console_text(&console).contains(&digest("cd")));
}

#[test]
fn a_tag_whose_resolution_cannot_be_recorded_is_not_run() {
    let dir = scratch("unwritable");
    // A file where the state directory should be: nothing can be recorded.
    fs::write(&dir, "").unwrap();
    let (clock, console) = (FakeClock::default(), console());
    clock.give_up_after.set(Some(2));
    let mut puller = FakePuller::new(vec![Ok(digest("ab"))]);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run("acme/app:v1", &mut puller, &dir, &clock, &console)
    }));
    assert!(result.is_err(), "it must keep retrying, not run");
    // The image was never pulled by the digest that could not be recorded.
    assert!(puller.pulled.iter().all(|pulled| pulled.ends_with(":v1")));
    assert!(console_text(&console).contains("the image's digest"));
}

#[test]
fn an_unreadable_record_is_resolved_again_and_replaced() {
    let dir = scratch("unreadable");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("image-digest"), "garbage").unwrap();
    let (clock, console) = (FakeClock::default(), console());
    let mut puller = FakePuller::new(vec![Ok(digest("ab")), Ok(digest("ab"))]);
    run("acme/app:v1", &mut puller, &dir, &clock, &console);
    assert!(console_text(&console).contains("cannot be used"));
    assert_eq!(
        DigestRecord::new(&dir)
            .read("docker.io/acme/app:v1")
            .unwrap(),
        Recorded::Digest(digest("ab"))
    );
}
