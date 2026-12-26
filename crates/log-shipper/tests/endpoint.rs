//! The shipper against a fake endpoint, over TLS, with a journal in memory.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use origin_log_shipper::{
    Config, Entry, HttpsTransport, Identifier, Position, Reporter, Selection, Shipper, Source,
    TokenSource, start,
};
use prost::Message;
use rustls::pki_types::PrivateKeyDer;

/// The messages as the protocol has them, written apart from the crate's.
mod wire {
    use prost::Message;

    #[derive(Clone, PartialEq, Message)]
    pub struct Request {
        #[prost(message, repeated, tag = "1")]
        pub resource_logs: Vec<ResourceLogs>,
    }
    #[derive(Clone, PartialEq, Message)]
    pub struct ResourceLogs {
        #[prost(bytes, optional, tag = "1")]
        pub resource: Option<Vec<u8>>,
        #[prost(message, repeated, tag = "2")]
        pub scope_logs: Vec<ScopeLogs>,
    }
    #[derive(Clone, PartialEq, Message)]
    pub struct ScopeLogs {
        #[prost(message, repeated, tag = "2")]
        pub log_records: Vec<LogRecord>,
    }
    #[derive(Clone, PartialEq, Message)]
    pub struct LogRecord {
        #[prost(fixed64, tag = "1")]
        pub time: u64,
        #[prost(int32, tag = "2")]
        pub severity: i32,
        #[prost(message, optional, tag = "5")]
        pub body: Option<Value>,
        #[prost(message, repeated, tag = "6")]
        pub attributes: Vec<KeyValue>,
    }
    #[derive(Clone, PartialEq, Message)]
    pub struct Value {
        #[prost(string, tag = "1")]
        pub text: String,
    }
    #[derive(Clone, PartialEq, Message)]
    pub struct KeyValue {
        #[prost(string, tag = "1")]
        pub key: String,
        #[prost(message, optional, tag = "2")]
        pub value: Option<Value>,
    }
    #[derive(Clone, PartialEq, Message)]
    pub struct Response {
        #[prost(message, optional, tag = "1")]
        pub partial: Option<Partial>,
    }
    #[derive(Clone, PartialEq, Message)]
    pub struct Partial {
        #[prost(int64, tag = "1")]
        pub rejected: i64,
        #[prost(string, tag = "2")]
        pub message: String,
    }
    #[derive(Clone, PartialEq, Message)]
    pub struct Status {
        #[prost(string, tag = "2")]
        pub message: String,
    }
}

const TOKEN: &str = "very-secret-token";

enum Answer {
    Status(u16, Vec<(&'static str, String)>, Vec<u8>),
    /// The connection ends without an answer.
    HangUp,
    /// `200`, after a while.
    Slow(Duration),
}

fn status(code: u16) -> Answer {
    Answer::Status(code, Vec::new(), Vec::new())
}

#[derive(Clone)]
struct Received {
    at: Instant,
    /// The request's line and headers, in lower case.
    head: String,
    records: Vec<wire::LogRecord>,
}

#[derive(Default)]
struct Script {
    answers: VecDeque<Answer>,
    /// Answered once `answers` is used up; `200` without.
    then: Option<u16>,
    received: Vec<Received>,
}

struct Endpoint {
    addr: SocketAddr,
    certificate: Vec<u8>,
    script: Arc<Mutex<Script>>,
}

impl Endpoint {
    fn new() -> Self {
        let made = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let certificate = made.cert.der().to_vec();
        let key = PrivateKeyDer::try_from(made.signing_key.serialize_der()).unwrap();
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![made.cert.der().clone()], key)
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let script = Arc::new(Mutex::new(Script::default()));
        let shared = script.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (tls, script) = (tls.clone(), shared.clone());
                thread::spawn(move || serve(stream, tls, &script));
            }
        });
        Endpoint {
            addr,
            certificate,
            script,
        }
    }

    fn answer(&self, answer: Answer) {
        self.script.lock().unwrap().answers.push_back(answer);
    }

    fn then(&self, status: Option<u16>) {
        self.script.lock().unwrap().then = status;
    }

    fn received(&self) -> Vec<Received> {
        self.script.lock().unwrap().received.clone()
    }

    /// The bodies of the records of every request, in order.
    fn bodies(&self) -> Vec<String> {
        self.received()
            .iter()
            .flat_map(|request| &request.records)
            .map(body)
            .collect()
    }

    fn transport(&self) -> HttpsTransport {
        HttpsTransport::with_der_roots(
            std::slice::from_ref(&self.certificate),
            Duration::from_secs(5),
        )
    }
}

fn body(record: &wire::LogRecord) -> String {
    record.body.clone().unwrap().text
}

fn serve(stream: TcpStream, tls: Arc<rustls::ServerConfig>, script: &Mutex<Script>) -> Option<()> {
    let connection = rustls::ServerConnection::new(tls).ok()?;
    let mut stream = BufReader::new(rustls::StreamOwned::new(connection, stream));
    loop {
        let mut head = String::new();
        loop {
            let mut line = String::new();
            if stream.read_line(&mut line).ok()? == 0 {
                return Some(());
            }
            if line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        let head = head.to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))?
            .trim()
            .parse()
            .ok()?;
        let mut compressed = vec![0; length];
        stream.read_exact(&mut compressed).ok()?;
        let mut plain = Vec::new();
        GzDecoder::new(compressed.as_slice())
            .read_to_end(&mut plain)
            .unwrap();
        let request = wire::Request::decode(plain.as_slice()).unwrap();
        assert!(request.resource_logs.iter().all(|r| r.resource.is_none()));
        let records = request
            .resource_logs
            .into_iter()
            .flat_map(|r| r.scope_logs)
            .flat_map(|s| s.log_records)
            .collect();
        let answer = {
            let mut script = script.lock().unwrap();
            script.received.push(Received {
                at: Instant::now(),
                head,
                records,
            });
            let then = script.then.map_or_else(|| status(200), status);
            script.answers.pop_front().unwrap_or(then)
        };
        let (code, headers, body) = match answer {
            Answer::HangUp => return Some(()),
            Answer::Slow(delay) => {
                thread::sleep(delay);
                (200, Vec::new(), Vec::new())
            }
            Answer::Status(code, headers, body) => (code, headers, body),
        };
        let mut reply = format!("HTTP/1.1 {code} X\r\nContent-Length: {}\r\n", body.len());
        for (name, value) in headers {
            reply.push_str(&format!("{name}: {value}\r\n"));
        }
        reply.push_str("\r\n");
        let out = stream.get_mut();
        out.write_all(reply.as_bytes()).ok()?;
        out.write_all(&body).ok()?;
        out.flush().ok()?;
    }
}

/// A journal in memory that keeps the newest `capacity` entries.
#[derive(Clone)]
struct Memory(Arc<Mutex<(VecDeque<Entry>, u64)>>, usize);

impl Memory {
    fn new(capacity: usize) -> Self {
        Memory(Arc::default(), capacity)
    }

    fn log(&self, identifier: &str, priority: u8, message: &str) {
        let mut journal = self.0.lock().unwrap();
        journal.1 += 1;
        let seqnum = journal.1;
        journal.0.push_back(Entry {
            cursor: format!("s=m;i={seqnum:x}"),
            sequence: "m".into(),
            seqnum,
            realtime_usec: seqnum,
            priority: Some(priority),
            identifier: Some(identifier.into()),
            transport: Some("journal".into()),
            stream: (identifier == "app").then(|| "stdout".into()),
            container: (identifier == "app").then(|| "main".into()),
            message: message.into(),
        });
        if journal.0.len() > self.1 {
            journal.0.pop_front();
        }
    }

    fn app(&self, message: &str) {
        self.log("app", 6, message);
    }
}

impl Source for Memory {
    fn read(
        &mut self,
        after: Option<&Position>,
        visit: &mut dyn FnMut(Entry) -> bool,
    ) -> io::Result<()> {
        let entries: Vec<Entry> = self.0.lock().unwrap().0.iter().cloned().collect();
        for entry in entries {
            if after.is_none_or(|after| entry.seqnum > after.seqnum) && !visit(entry) {
                break;
            }
        }
        Ok(())
    }
}

struct Token;

impl TokenSource for Token {
    fn token(&self) -> Result<String, String> {
        Ok(TOKEN.into())
    }
}

#[derive(Clone, Default)]
struct Reports(Arc<Mutex<Vec<String>>>);

impl Reporter for Reports {
    fn report(&self, message: &str) {
        self.0.lock().unwrap().push(message.into());
    }
}

impl Reports {
    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

fn run(endpoint: &Endpoint, journal: &Memory, dir: &Path, reports: &Reports) -> Shipper {
    run_every(endpoint, journal, dir, reports, Duration::from_millis(10))
}

fn run_every(
    endpoint: &Endpoint,
    journal: &Memory,
    dir: &Path,
    reports: &Reports,
    interval: Duration,
) -> Shipper {
    let config = Config {
        url: format!("https://{}/v1/logs", endpoint.addr),
        headers: vec![("x-origincloud-log-group".into(), "//the/group".into())],
        selection: Selection {
            identifiers: vec![Identifier {
                name: "app".into(),
                transport: Some("journal".into()),
            }],
            max_priority: Some(4),
        },
        position_file: dir.join("position"),
        own_identifier: "shipper".into(),
        interval,
        retry_start: Duration::from_millis(10),
        retry_max: Duration::from_millis(50),
    };
    start(
        config,
        journal.clone(),
        Token,
        endpoint.transport(),
        reports.clone(),
    )
}

fn until(what: &str, condition: impl Fn() -> bool) {
    let started = Instant::now();
    while !condition() {
        assert!(started.elapsed() < Duration::from_secs(10), "no {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn selected_entries_arrive_with_the_token_and_the_group() {
    let (endpoint, journal) = (Endpoint::new(), Memory::new(100));
    let dir = tempfile::tempdir().unwrap();
    journal.app("hello");
    journal.log("chatty", 6, "not shipped");
    journal.log("kernel", 4, "a warning");
    let _shipper = run(&endpoint, &journal, dir.path(), &Reports::default());
    until("records", || endpoint.bodies().len() == 2);

    let request = &endpoint.received()[0];
    assert!(request.head.starts_with("post /v1/logs "));
    for header in [
        "content-type: application/x-protobuf",
        "content-encoding: gzip",
        "x-origincloud-log-group: //the/group",
        &format!("authorization: bearer {TOKEN}"),
    ] {
        assert!(request.head.contains(header), "{header}: {}", request.head);
    }
    let [app, kernel] = &request.records[..] else {
        panic!("{:?}", request.records);
    };
    assert_eq!(
        (body(app), app.severity, app.time),
        ("hello".into(), 9, 1000)
    );
    let attributes: Vec<(String, String)> = app
        .attributes
        .iter()
        .map(|a| (a.key.clone(), a.value.clone().unwrap().text))
        .collect();
    assert_eq!(
        attributes,
        [
            ("syslog.identifier".into(), "app".into()),
            ("log.iostream".into(), "stdout".into()),
            ("container.name".into(), "main".into())
        ]
    );
    assert_eq!((body(kernel), kernel.severity), ("a warning".into(), 13));

    // Later entries follow, and nothing is sent twice.
    journal.app("later");
    until("the later record", || endpoint.bodies().len() == 3);
    assert_eq!(endpoint.bodies(), ["hello", "a warning", "later"]);
}

#[test]
fn an_outage_is_retried_until_it_ends_and_loses_nothing() {
    let (endpoint, journal) = (Endpoint::new(), Memory::new(100));
    let dir = tempfile::tempdir().unwrap();
    endpoint.answer(Answer::HangUp);
    endpoint.answer(status(503));
    endpoint.answer(status(502));
    let reports = Reports::default();
    journal.app("one");
    let _shipper = run(&endpoint, &journal, dir.path(), &reports);
    until("four attempts", || endpoint.received().len() == 4);
    assert_eq!(endpoint.bodies(), ["one"; 4]);
    journal.app("two");
    until("the next batch", || endpoint.received().len() == 5);
    assert_eq!(endpoint.bodies()[4], "two");
    assert!(reports.all().is_empty(), "{:?}", reports.all());
}

#[test]
fn retry_after_is_waited_out() {
    let (endpoint, journal) = (Endpoint::new(), Memory::new(100));
    let dir = tempfile::tempdir().unwrap();
    endpoint.answer(Answer::Status(
        429,
        vec![("Retry-After", "1".into())],
        Vec::new(),
    ));
    journal.app("one");
    let _shipper = run(&endpoint, &journal, dir.path(), &Reports::default());
    until("the retry", || endpoint.received().len() == 2);
    let received = endpoint.received();
    assert!(received[1].at - received[0].at >= Duration::from_secs(1));
}

#[test]
fn a_refusal_is_reported_once_and_not_retried() {
    let (endpoint, journal) = (Endpoint::new(), Memory::new(100));
    let dir = tempfile::tempdir().unwrap();
    let why = wire::Status {
        message: format!("no such group for {TOKEN}\n"),
    };
    endpoint.answer(Answer::Status(404, Vec::new(), why.encode_to_vec()));
    endpoint.answer(status(404));
    let reports = Reports::default();
    journal.app("one");
    let _shipper = run(&endpoint, &journal, dir.path(), &reports);
    until("the first", || endpoint.received().len() == 1);
    journal.app("two");
    until("the second", || endpoint.received().len() == 2);
    journal.app("three");
    until("the third", || endpoint.received().len() == 3);
    assert_eq!(endpoint.bodies(), ["one", "two", "three"]);
    assert_eq!(
        reports.all(),
        [
            "the log endpoint answers 404: no such group for <redacted> ; \
          the entries it refuses are not sent"
        ]
    );
}

#[test]
fn a_partial_success_names_how_many_and_why() {
    let (endpoint, journal) = (Endpoint::new(), Memory::new(100));
    let dir = tempfile::tempdir().unwrap();
    let answer = wire::Response {
        partial: Some(wire::Partial {
            rejected: 2,
            message: "too old".into(),
        }),
    }
    .encode_to_vec();
    for _ in 0..2 {
        endpoint.answer(Answer::Status(200, Vec::new(), answer.clone()));
    }
    let reports = Reports::default();
    journal.app("one");
    let _shipper = run(&endpoint, &journal, dir.path(), &reports);
    until("the first", || endpoint.received().len() == 1);
    journal.app("two");
    until("the second", || endpoint.received().len() == 2);
    journal.app("three");
    until("the third", || endpoint.received().len() == 3);
    assert_eq!(endpoint.bodies(), ["one", "two", "three"]);
    assert_eq!(
        reports.all(),
        ["the log endpoint refused 2 entries: too old"]
    );
}

#[test]
fn a_slow_answer_holds_nothing_up_and_what_the_journal_drops_is_counted() {
    let (endpoint, journal) = (Endpoint::new(), Memory::new(3));
    let dir = tempfile::tempdir().unwrap();
    endpoint.answer(Answer::Slow(Duration::from_millis(500)));
    journal.app("first");
    let _shipper = run(&endpoint, &journal, dir.path(), &Reports::default());
    until("the slow request", || endpoint.received().len() == 1);
    let started = Instant::now();
    for n in 1..=10 {
        journal.app(&n.to_string());
    }
    assert!(started.elapsed() < Duration::from_millis(400));
    until("the rest", || endpoint.bodies().len() == 5);
    assert_eq!(
        endpoint.bodies(),
        [
            "first",
            "7 journal entries were lost: the journal wrapped before they were sent",
            "8",
            "9",
            "10"
        ]
    );
}

#[test]
fn a_restart_goes_on_where_it_was_and_counts_what_is_gone() {
    let (endpoint, journal) = (Endpoint::new(), Memory::new(3));
    let dir = tempfile::tempdir().unwrap();
    // Nothing is accepted before the restart, so the position is only where
    // the first batch starts.
    endpoint.then(Some(503));
    journal.app("1");
    let shipper = run(&endpoint, &journal, dir.path(), &Reports::default());
    until("an attempt", || !endpoint.received().is_empty());
    shipper.finish(Duration::from_millis(20));
    for n in 2..=5 {
        journal.app(&n.to_string());
    }
    endpoint.then(None);
    let before = endpoint.received().len();
    let shipper = run(&endpoint, &journal, dir.path(), &Reports::default());
    until("the rest", || endpoint.received().len() > before);
    shipper.finish(Duration::from_secs(5));
    assert_eq!(
        endpoint.bodies()[before..],
        [
            "2 journal entries were lost: the journal wrapped before they were sent",
            "3",
            "4",
            "5"
        ]
    );

    // And a third one finds nothing left.
    let sent = endpoint.received().len();
    run(&endpoint, &journal, dir.path(), &Reports::default()).finish(Duration::from_secs(5));
    assert_eq!(endpoint.received().len(), sent);
}

#[test]
fn finishing_sends_what_is_left() {
    let (endpoint, journal) = (Endpoint::new(), Memory::new(5000));
    let dir = tempfile::tempdir().unwrap();
    for n in 0..2500 {
        journal.app(&n.to_string());
    }
    let shipper = run(&endpoint, &journal, dir.path(), &Reports::default());
    let started = Instant::now();
    shipper.finish(Duration::from_secs(10));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(endpoint.bodies().len(), 2500);
    assert!(endpoint.received().iter().all(|r| r.records.len() <= 1000));
}

#[test]
fn finishing_during_a_request_or_a_long_delay_still_sends_the_rest() {
    let (endpoint, journal) = (Endpoint::new(), Memory::new(100));
    let dir = tempfile::tempdir().unwrap();
    endpoint.answer(Answer::Slow(Duration::from_millis(300)));
    journal.app("one");
    let shipper = run_every(
        &endpoint,
        &journal,
        dir.path(),
        &Reports::default(),
        Duration::from_secs(60),
    );
    until("the request", || endpoint.received().len() == 1);
    journal.app("two");
    let started = Instant::now();
    shipper.finish(Duration::from_secs(10));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(endpoint.bodies(), ["one", "two"]);

    // And one that was waiting to retry, which fails once more.
    let dir = tempfile::tempdir().unwrap();
    let journal = Memory::new(100);
    let before = endpoint.received().len();
    for answer in [
        Answer::Status(503, vec![("Retry-After", "600".into())], Vec::new()),
        status(503),
    ] {
        endpoint.answer(answer);
    }
    journal.app("three");
    let shipper = run(&endpoint, &journal, dir.path(), &Reports::default());
    until("the refusal", || endpoint.received().len() == before + 1);
    shipper.finish(Duration::from_secs(10));
    assert_eq!(endpoint.bodies()[before..], ["three"; 3]);
}

#[test]
fn finishing_ends_at_its_limit_when_the_endpoint_does_not_answer() {
    for answer in [Some(503), None] {
        let (endpoint, journal) = (Endpoint::new(), Memory::new(100));
        let dir = tempfile::tempdir().unwrap();
        match answer {
            Some(status) => endpoint.then(Some(status)),
            None => endpoint.answer(Answer::Slow(Duration::from_secs(30))),
        }
        journal.app("one");
        let shipper = run(&endpoint, &journal, dir.path(), &Reports::default());
        until("an attempt", || !endpoint.received().is_empty());
        let started = Instant::now();
        shipper.finish(Duration::from_millis(300));
        assert!(started.elapsed() < Duration::from_secs(2), "{answer:?}");
    }
}
