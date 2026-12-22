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
    /// The credentials each pull was given.
    credentials: Vec<Option<Credential>>,
}

impl FakePuller {
    fn new(script: Vec<Result<String, PullError>>) -> Self {
        FakePuller {
            script: script.into(),
            pulled: Vec::new(),
            credentials: Vec::new(),
        }
    }
}

impl ImagePuller for FakePuller {
    fn pull(
        &mut self,
        reference: &Reference,
        credential: Option<&Credential>,
    ) -> Result<String, PullError> {
        self.credentials.push(credential.cloned());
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

/// A block without `registryCredentials`.
struct NoCredentials;

impl CredentialSource for NoCredentials {
    fn lookup(&self, _: &str) -> Result<Lookup, String> {
        Ok(Lookup::Anonymous)
    }
}

/// Answers from a script and remembers the registries it was asked for.
struct FakeCredentials {
    script: RefCell<VecDeque<Result<Lookup, String>>>,
    asked: RefCell<Vec<String>>,
}

impl FakeCredentials {
    fn new(script: Vec<Result<Lookup, String>>) -> Self {
        FakeCredentials {
            script: RefCell::new(script.into()),
            asked: RefCell::default(),
        }
    }
}

impl CredentialSource for FakeCredentials {
    fn lookup(&self, registry: &str) -> Result<Lookup, String> {
        self.asked.borrow_mut().push(registry.to_string());
        self.script
            .borrow_mut()
            .pop_front()
            .expect("more lookups than scripted")
    }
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
        &NoCredentials,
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

fn run_with(
    credentials: &FakeCredentials,
    puller: &mut FakePuller,
    dir: &PathBuf,
    clock: &FakeClock,
    console: &Console,
) -> PinnedImage {
    ensure_image(
        &image("registry.example.com/app:v1"),
        puller,
        credentials,
        &DigestRecord::new(dir),
        clock,
        console,
    )
}

const PASSWORD: &str = "origin-registry-password-7f3a";

fn found(password: &str) -> Result<Lookup, String> {
    Ok(Lookup::Found(Credential::new("alice", password)))
}

#[test]
fn credentials_are_looked_up_again_for_each_pull_and_retry() {
    let dir = scratch("credentials");
    let (clock, console) = (FakeClock::default(), console());
    let credentials = FakeCredentials::new(vec![
        Err("registryCredentials: cannot fetch the secret: not yet".to_string()),
        found("wrong"),
        found(PASSWORD),
        found(PASSWORD),
    ]);
    let mut puller = FakePuller::new(vec![
        Err(PullError::new("401 Unauthorized")),
        Ok(digest("ab")),
        Ok(digest("ab")),
    ]);
    run_with(&credentials, &mut puller, &dir, &clock, &console);
    assert_eq!(*credentials.asked.borrow(), ["registry.example.com"; 4]);
    // No pull without the credentials the block asks for.
    let passwords: Vec<_> = puller
        .credentials
        .iter()
        .map(|c| c.as_ref().expect("credentials").password())
        .collect();
    assert_eq!(passwords, ["wrong", PASSWORD, PASSWORD]);
    assert_eq!(clock.sleeps.borrow().len(), 2);
    let text = console_text(&console);
    assert!(
        text.contains("failed: registryCredentials: cannot fetch the secret: not yet"),
        "{text}"
    );
    assert!(text.contains("401 Unauthorized"), "{text}");
    assert!(!text.contains(PASSWORD), "{text}");
}

#[test]
fn an_error_that_repeats_the_credentials_reaches_the_console_without_them() {
    let dir = scratch("echo");
    let (clock, console) = (FakeClock::default(), console());
    let credentials = FakeCredentials::new((0..3).map(|_| found(PASSWORD)).collect());
    // `alice:<PASSWORD>` as basic authentication sends it.
    let basic = "YWxpY2U6b3JpZ2luLXJlZ2lzdHJ5LXBhc3N3b3JkLTdmM2E=";
    let mut puller = FakePuller::new(vec![
        Err(PullError::new(format!(
            "denied: {PASSWORD}, Authorization: Basic {basic}"
        ))),
        Ok(digest("ab")),
        Ok(digest("ab")),
    ]);
    run_with(&credentials, &mut puller, &dir, &clock, &console);
    let text = console_text(&console);
    assert!(text.contains("denied: <redacted>"), "{text}");
    assert!(!text.contains(PASSWORD) && !text.contains(basic), "{text}");
}

#[test]
fn without_an_entry_the_registry_is_named_and_the_pull_is_anonymous() {
    let dir = scratch("no-entry");
    let (clock, console) = (FakeClock::default(), console());
    let credentials = FakeCredentials::new(vec![Ok(Lookup::NoEntry), Ok(Lookup::NoEntry)]);
    let mut puller = FakePuller::new(vec![Ok(digest("ab")), Ok(digest("ab"))]);
    run_with(&credentials, &mut puller, &dir, &clock, &console);
    assert_eq!(puller.credentials, [None, None]);
    let text = console_text(&console);
    assert!(
        text.contains("registryCredentials has no entry for registry.example.com"),
        "{text}"
    );
}
