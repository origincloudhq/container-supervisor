use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::time::Duration;

use super::http::{Method, Request, Response, Transport};
use super::*;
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

/// Answers from a script; a request past its end is a test failure.
type Seen = Vec<(Method, Vec<(&'static str, String)>)>;

struct FakeTransport {
    script: RefCell<VecDeque<io::Result<Response>>>,
    seen: RefCell<Seen>,
}

impl FakeTransport {
    fn new(script: Vec<io::Result<Response>>) -> Self {
        FakeTransport {
            script: RefCell::new(script.into()),
            seen: RefCell::default(),
        }
    }
}

impl Transport for &FakeTransport {
    fn send(&self, request: &Request) -> io::Result<Response> {
        self.seen
            .borrow_mut()
            .push((request.method, request.headers.clone()));
        self.script
            .borrow_mut()
            .pop_front()
            .expect("more requests than scripted")
    }
}

#[derive(Default)]
struct FakeClock {
    now: Cell<Duration>,
    sleeps: RefCell<Vec<Duration>>,
}

impl Clock for &FakeClock {
    fn now(&self) -> Duration {
        self.now.get()
    }
    fn sleep(&self, duration: Duration) {
        self.sleeps.borrow_mut().push(duration);
        self.now.set(self.now.get() + duration);
    }
}

fn status(status: u16) -> io::Result<Response> {
    Ok(Response {
        status,
        body: Vec::new(),
    })
}

fn ok(body: &str) -> io::Result<Response> {
    Ok(Response {
        status: 200,
        body: body.as_bytes().to_vec(),
    })
}

fn refused() -> io::Result<Response> {
    Err(io::Error::from(io::ErrorKind::ConnectionRefused))
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn fetch(script: Vec<io::Result<Response>>) -> (Vec<u8>, FakeTransport, FakeClock, String) {
    let transport = FakeTransport::new(script);
    let clock = FakeClock::default();
    let console = console();
    let body = MetadataClient::new(&transport, &clock, &console).fetch_image_config();
    let text = console_text(&console);
    (body, transport, clock, text)
}

#[test]
fn gets_a_token_and_reads_the_config_with_it() {
    let (body, transport, clock, console) = fetch(vec![ok("tok\n"), ok("{\"a\":1}")]);
    assert_eq!(body, b"{\"a\":1}");
    let seen = transport.seen.borrow();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, Method::Put);
    assert_eq!(
        seen[0].1,
        vec![(
            "X-Origincloud-Metadata-Token-TTL-Seconds",
            "21600".to_string()
        )]
    );
    assert_eq!(seen[1].0, Method::Get);
    assert_eq!(
        seen[1].1,
        vec![("X-Origincloud-Metadata-Token", "tok".to_string())]
    );
    assert!(clock.sleeps.borrow().is_empty());
    assert_eq!(console, "");
}

#[test]
fn a_401_for_a_token_in_use_gets_a_new_one_at_once() {
    let (body, transport, clock, console) = fetch(vec![
        ok("old"),
        status(404),
        status(401), // the old token has expired by now
        ok("new"),
        ok("{\"ok\":true}"),
    ]);
    assert_eq!(body, b"{\"ok\":true}");
    let seen = transport.seen.borrow();
    assert_eq!(
        seen[1].1,
        vec![("X-Origincloud-Metadata-Token", "old".to_string())]
    );
    assert_eq!(
        seen[4].1,
        vec![("X-Origincloud-Metadata-Token", "new".to_string())]
    );
    // Only the 404 waited.
    assert_eq!(*clock.sleeps.borrow(), vec![secs(1)]);
    assert_eq!(console, "");
}

#[test]
fn a_token_refused_right_after_it_was_issued_backs_off() {
    let (_, _, clock, _) = fetch(vec![ok("t1"), status(401), ok("t2"), ok("{}")]);
    // The first token was issued for the attempt that got the 401.
    assert_eq!(*clock.sleeps.borrow(), vec![secs(1)]);
}

#[test]
fn every_answer_other_than_200_and_every_connection_error_is_retried() {
    let (body, _, clock, _) = fetch(vec![
        refused(),   // no token
        status(503), // token refused
        ok("tok"),
        status(404),
        status(503),
        status(500),
        Err(io::Error::from(io::ErrorKind::TimedOut)),
        status(418),
        ok("{}"),
    ]);
    assert_eq!(body, b"{}");
    assert_eq!(clock.sleeps.borrow().len(), 7);
}

#[test]
fn the_backoff_doubles_up_to_a_bound_and_never_gives_up() {
    let mut script = vec![ok("tok")];
    script.extend((0..40).map(|_| status(503)));
    script.push(ok("{}"));
    let (body, _, clock, _) = fetch(script);
    assert_eq!(body, b"{}");
    let sleeps = clock.sleeps.borrow();
    assert_eq!(
        sleeps[..6],
        [secs(1), secs(2), secs(4), secs(8), secs(16), secs(30)]
    );
    assert!(sleeps[5..].iter().all(|d| *d == secs(30)));
    assert_eq!(sleeps.len(), 40);
}

#[test]
fn a_404_is_written_to_the_console_after_five_minutes_and_only_once() {
    // 1+2+4+8+16 s, then 30 s steps: 10 minutes of 404.
    let mut script = vec![ok("tok")];
    script.extend((0..25).map(|_| status(404)));
    script.push(ok("{}"));
    let (_, _, clock, console) = fetch(script);
    assert!(clock.now.get() > secs(5 * 60));
    let reports: Vec<_> = console
        .lines()
        .filter(|l| l.contains("no image config"))
        .collect();
    assert_eq!(reports.len(), 1, "{console}");
    assert!(reports[0].contains("404"));
    assert!(console.contains("answers again"));
}

#[test]
fn a_404_that_ends_within_five_minutes_stays_off_the_console() {
    let mut script = vec![ok("tok")];
    script.extend((0..5).map(|_| status(404)));
    script.push(ok("{}"));
    let (_, _, _, console) = fetch(script);
    assert_eq!(console, "");
}

#[test]
fn other_failures_are_written_after_a_minute() {
    let mut script = vec![refused()];
    script.extend((0..8).map(|_| refused()));
    script.push(ok("tok"));
    script.push(ok("{}"));
    let (_, _, _, console) = fetch(script);
    assert!(console.contains("not reachable"), "{console}");
    assert_eq!(console.matches("not reachable").count(), 1);
}

#[test]
fn an_empty_token_is_a_failure() {
    let (body, _, clock, _) = fetch(vec![ok("  \n"), ok("tok"), ok("{}")]);
    assert_eq!(body, b"{}");
    assert_eq!(*clock.sleeps.borrow(), vec![secs(1)]);
}

#[test]
fn the_token_never_reaches_the_console() {
    let mut script = vec![ok("s3cr3t-token")];
    script.extend((0..30).map(|_| status(404)));
    script.push(ok("{}"));
    let (_, _, _, console) = fetch(script);
    assert!(!console.contains("s3cr3t-token"));
}
