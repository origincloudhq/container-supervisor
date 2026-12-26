//! The loop: read a batch, send it, remember where it ended.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use prost::Message;

use crate::http::{Reply, Transport};
use crate::journal::{Entry, Source};
use crate::otlp::{self, KeyValue, LogRecord};
use crate::position::Position;

/// A request holds at most this many records, and about this many bytes of
/// their messages.
const MAX_RECORDS: usize = 1000;
const MAX_BYTES: usize = 512 * 1024;
/// Entries looked at for one batch, so that the position moves on through a
/// journal full of entries that are not selected.
const MAX_SCANNED: usize = 20_000;
/// How long retries go on before the reporter hears of them.
const FAILURE_GRACE: Duration = Duration::from_secs(60);
/// No `Retry-After` holds a batch back longer than this.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(3600);
/// Of what a server says, this much is reported.
const MAX_SHOWN: usize = 500;
/// Distinct reports remembered so as not to repeat them.
const MAX_REMEMBERED: usize = 32;

/// Which entries are shipped.
#[derive(Clone, Debug, Default)]
pub struct Selection {
    /// All entries of these programs.
    pub identifiers: Vec<Identifier>,
    /// Of every program, the entries of this syslog priority and the more
    /// severe ones.
    pub max_priority: Option<u8>,
}

/// A program's `SYSLOG_IDENTIFIER`.
#[derive(Clone, Debug)]
pub struct Identifier {
    pub name: String,
    /// Only the entries that reached journald this way.
    pub transport: Option<String>,
}

impl Selection {
    fn takes(&self, entry: &Entry) -> bool {
        let severe = matches!(
            (self.max_priority, entry.priority),
            (Some(max), Some(priority)) if priority <= max
        );
        severe
            || self.identifiers.iter().any(|identifier| {
                entry.identifier.as_deref() == Some(&identifier.name)
                    && identifier
                        .transport
                        .as_ref()
                        .is_none_or(|transport| entry.transport.as_ref() == Some(transport))
            })
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    /// The logs endpoint, `https://…/v1/logs`.
    pub url: String,
    /// Sent with every request, besides `Authorization`, the content type and
    /// the encoding.
    pub headers: Vec<(String, String)>,
    pub selection: Selection,
    /// Where the position is kept. It should live as long as the journal.
    pub position_file: PathBuf,
    /// The `syslog.identifier` of the record that counts lost entries.
    pub own_identifier: String,
    /// How long after a batch that was not full the journal is read again.
    pub interval: Duration,
    /// The first and the longest delay of retries.
    pub retry_start: Duration,
    pub retry_max: Duration,
}

/// The token of `Authorization: Bearer`, asked for before every request. An
/// error is retried.
pub trait TokenSource: Send {
    fn token(&self) -> Result<String, String>;
}

/// Where the shipper says what is wrong. Each thing is said once.
pub trait Reporter: Send {
    fn report(&self, message: &str);
}

#[derive(Default)]
struct State {
    /// Set by [`Shipper::finish`].
    deadline: Option<Instant>,
    done: bool,
}

#[derive(Default)]
struct Control {
    state: Mutex<State>,
    changed: Condvar,
}

impl Control {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn deadline(&self) -> Option<Instant> {
        self.lock().deadline
    }

    /// Waits `duration`, or until [`Shipper::finish`] is called; not at all
    /// once it was.
    fn idle(&self, duration: Duration) {
        let _ = self
            .changed
            .wait_timeout_while(self.lock(), duration, |state| state.deadline.is_none());
    }

    /// The delay before trying again. [`Shipper::finish`] cuts it short; while
    /// finishing it is waited out, no longer than to the deadline.
    fn back_off(&self, duration: Duration) {
        match self.deadline() {
            Some(deadline) => {
                thread::sleep(duration.min(deadline.saturating_duration_since(Instant::now())));
            }
            None => self.idle(duration),
        }
    }
}

/// The running shipper.
pub struct Shipper {
    control: Arc<Control>,
}

impl Shipper {
    /// Sends what the journal has by now, and returns when that is done, or
    /// after `limit`. Every caller waits.
    pub fn finish(&self, limit: Duration) {
        let mut state = self.control.lock();
        let deadline = *state.deadline.get_or_insert_with(|| Instant::now() + limit);
        self.control.changed.notify_all();
        let left = deadline.saturating_duration_since(Instant::now());
        let _ = self
            .control
            .changed
            .wait_timeout_while(state, left, |state| !state.done);
    }
}

/// Starts shipping on a thread of its own.
pub fn start(
    config: Config,
    source: impl Source + 'static,
    token: impl TokenSource + 'static,
    transport: impl Transport + 'static,
    reporter: impl Reporter + 'static,
) -> Shipper {
    let control = Arc::new(Control::default());
    let mut worker = Worker {
        position: Position::load(&config.position_file),
        config,
        source,
        token,
        transport,
        reporter,
        control: control.clone(),
        reported: BTreeSet::new(),
        save_failed: false,
        refusals: 0,
    };
    let done = control.clone();
    thread::spawn(move || {
        worker.run();
        done.lock().done = true;
        done.changed.notify_all();
    });
    Shipper { control }
}

/// What one read gave.
struct Batch {
    records: Vec<LogRecord>,
    /// The last entry looked at.
    end: Option<Position>,
    /// There is more to read right away.
    full: bool,
}

/// What became of a request.
enum Outcome {
    /// Accepted, in part maybe.
    Delivered,
    /// Can't succeed.
    Refused,
    /// The time to finish is up.
    GaveUp,
}

struct Worker<S, T, P, R> {
    config: Config,
    source: S,
    token: T,
    transport: P,
    reporter: R,
    control: Arc<Control>,
    position: Option<Position>,
    /// The refusals the reporter has heard of.
    reported: BTreeSet<String>,
    save_failed: bool,
    /// Batches refused in a row.
    refusals: u32,
}

impl<S: Source, T: TokenSource, P: Transport, R: Reporter> Worker<S, T, P, R> {
    fn run(&mut self) {
        let mut synced = false;
        let mut read_failures = 0;
        loop {
            let deadline = self.control.deadline();
            if let Some(deadline) = deadline {
                if Instant::now() >= deadline {
                    return;
                }
                if !synced {
                    self.source.sync();
                    synced = true;
                }
            }
            let batch = match self.read() {
                Ok(batch) => batch,
                Err(error) => {
                    if read_failures == 0 {
                        self.reporter
                            .report(&format!("cannot read the journal: {error}"));
                    }
                    read_failures += 1;
                    self.control.back_off(self.delay(read_failures));
                    continue;
                }
            };
            read_failures = 0;
            let Some(end) = batch.end else {
                // Nothing new.
                if synced {
                    return;
                }
                self.control.idle(self.config.interval);
                continue;
            };
            let outcome = if batch.records.is_empty() {
                Outcome::Delivered
            } else {
                self.send(&batch.records)
            };
            if matches!(outcome, Outcome::GaveUp) {
                return;
            }
            self.advance(end);
            // What was there after the sync is sent: what comes now would
            // keep a shutdown waiting for nothing.
            if synced && !batch.full {
                return;
            }
            match outcome {
                // The next one would most likely be refused too: leave it in
                // the journal for a while.
                Outcome::Refused if !synced => {
                    self.refusals += 1;
                    self.control.idle(self.delay(self.refusals));
                }
                _ if !batch.full => self.control.idle(self.config.interval),
                _ => {}
            }
        }
    }

    /// The delay after the `n`th failure in a row.
    fn delay(&self, n: u32) -> Duration {
        self.config
            .retry_start
            .saturating_mul(1 << n.saturating_sub(1).min(20))
            .min(self.config.retry_max)
    }

    fn advance(&mut self, end: Position) {
        if let Err(error) = end.save(&self.config.position_file)
            && !std::mem::replace(&mut self.save_failed, true)
        {
            self.reporter.report(&format!(
                "cannot save the position in the journal: {error}; a restart sends logs again"
            ));
        }
        self.position = Some(end);
    }

    fn read(&mut self) -> std::io::Result<Batch> {
        let mut batch = Batch {
            records: Vec::new(),
            end: None,
            full: false,
        };
        let mut last = self
            .position
            .as_ref()
            .map(|p| (p.sequence.clone(), p.seqnum));
        let mut first = None;
        let (mut scanned, mut bytes) = (0, 0);
        let config = &self.config;
        self.source.read(self.position.as_ref(), &mut |entry| {
            match &last {
                Some((sequence, seqnum)) if *sequence == entry.sequence => {
                    let lost = entry.seqnum.saturating_sub(seqnum + 1);
                    if lost > 0 {
                        batch.records.push(lost_record(config, lost, &entry));
                    }
                }
                Some(_) => {}
                None => {
                    first = Some(Position {
                        cursor: String::new(),
                        sequence: entry.sequence.clone(),
                        seqnum: entry.seqnum.saturating_sub(1),
                    });
                }
            }
            last = Some((entry.sequence.clone(), entry.seqnum));
            batch.end = Some(entry.position());
            scanned += 1;
            if config.selection.takes(&entry) {
                bytes += entry.message.len();
                batch.records.push(record(entry));
            }
            batch.full =
                batch.records.len() >= MAX_RECORDS || bytes >= MAX_BYTES || scanned >= MAX_SCANNED;
            !batch.full
        })?;
        // Before the first batch is sent, where it starts is put down: what
        // the journal drops from here on is counted, a restart or not.
        if let Some(first) = first {
            self.advance(first);
        }
        Ok(batch)
    }

    /// Sends `records`, retrying until they are answered for good.
    fn send(&mut self, records: &[LogRecord]) -> Outcome {
        let body = match otlp::request_body(records) {
            Ok(body) => body,
            Err(error) => {
                self.reporter
                    .report(&format!("cannot compress a batch of logs: {error}"));
                return Outcome::Refused;
            }
        };
        let mut failures = 0;
        let mut failing_since = None;
        let mut said = false;
        let mut finishing = false;
        loop {
            let (why, retry_after) = match self.attempt(&body) {
                Ok((reply, token)) => match reply.status {
                    200..=299 => {
                        if said {
                            self.reporter.report("sending logs again");
                        }
                        self.delivered(&reply, &token);
                        return Outcome::Delivered;
                    }
                    429 | 502 | 503 | 504 => {
                        (format!("answers {}", reply.status), reply.retry_after)
                    }
                    status => {
                        self.refused(status, &reply.body, &token);
                        return Outcome::Refused;
                    }
                },
                Err(why) => (why, None),
            };
            // The delays grown over a long outage would leave no time to try
            // again in: at the end they start over.
            if !finishing && self.control.deadline().is_some() {
                finishing = true;
                failures = 0;
            }
            failures += 1;
            let since = *failing_since.get_or_insert_with(Instant::now);
            if !said && since.elapsed() >= FAILURE_GRACE {
                said = true;
                self.reporter.report(&format!(
                    "cannot send logs for {} s: the log endpoint {why}; still trying",
                    since.elapsed().as_secs()
                ));
            }
            let delay = self
                .delay(failures)
                .max(retry_after.unwrap_or_default().min(MAX_RETRY_AFTER));
            // While finishing, a retry that would come too late is not waited
            // for.
            if let Some(deadline) = self.control.deadline()
                && Instant::now() + delay >= deadline
            {
                self.reporter.report(&format!(
                    "the rest of the logs is not sent: the log endpoint {why}"
                ));
                return Outcome::GaveUp;
            }
            self.control.back_off(delay);
        }
    }

    /// One request, and the token it went with.
    fn attempt(&self, body: &[u8]) -> Result<(Reply, String), String> {
        let token = self
            .token
            .token()
            .map_err(|error| format!("cannot be used without a token ({error})"))?;
        let authorization = format!("Bearer {token}");
        let mut headers = vec![
            ("Content-Type", "application/x-protobuf"),
            ("Content-Encoding", "gzip"),
            ("Authorization", authorization.as_str()),
        ];
        headers.extend(
            self.config
                .headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        );
        self.transport
            .post(&self.config.url, &headers, body)
            .map(|reply| (reply, token))
            .map_err(|error| format!("does not answer ({error})"))
    }

    /// An accepted batch, of which the server may have refused a part.
    fn delivered(&mut self, reply: &Reply, token: &str) {
        self.refusals = 0;
        // A later refusal is news again.
        self.reported.retain(|key| !key.starts_with("status "));
        let Some(partial) = otlp::ExportLogsServiceResponse::decode(reply.body.as_slice())
            .ok()
            .and_then(|answer| answer.partial_success)
        else {
            return;
        };
        if partial.rejected_log_records > 0 {
            let why = shown(&partial.error_message, token);
            let message = format!(
                "the log endpoint refused {} entries: {why}",
                partial.rejected_log_records
            );
            self.once(format!("partial {why}"), &message);
        }
    }

    fn refused(&mut self, status: u16, body: &[u8], token: &str) {
        let detail = otlp::Status::decode(body)
            .ok()
            .map(|status| shown(&status.message, token))
            .filter(|message| !message.is_empty())
            .map(|message| format!(": {message}"))
            .unwrap_or_default();
        self.once(
            format!("status {status}"),
            &format!(
                "the log endpoint answers {status}{detail}; the entries it refuses are not sent"
            ),
        );
    }

    fn once(&mut self, key: String, message: &str) {
        if self.reported.len() < MAX_REMEMBERED && self.reported.insert(key) {
            self.reporter.report(message);
        }
    }
}

/// What a server said, fit for a report.
fn shown(text: &str, token: &str) -> String {
    let text = if token.is_empty() {
        text.to_string()
    } else {
        text.replace(token, "<redacted>")
    };
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_SHOWN)
        .collect()
}

fn attribute(key: &str, value: impl Into<String>) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: otlp::text(value),
    }
}

fn new_record(usec: u64, priority: Option<u8>, body: String) -> LogRecord {
    let (severity_number, severity_text) = priority.map(otlp::severity).unwrap_or((0, ""));
    let nanos = usec.saturating_mul(1000);
    LogRecord {
        time_unix_nano: nanos,
        observed_time_unix_nano: nanos,
        severity_number,
        severity_text: severity_text.to_string(),
        body: otlp::text(body),
        attributes: Vec::new(),
    }
}

fn record(entry: Entry) -> LogRecord {
    let mut record = new_record(
        entry.realtime_usec,
        entry.priority,
        String::from_utf8_lossy(&entry.message).into_owned(),
    );
    if let Some(identifier) = entry.identifier {
        record
            .attributes
            .push(attribute("syslog.identifier", identifier));
    }
    if let Some(stream) = entry.stream {
        record.attributes.push(attribute("log.iostream", stream));
    }
    if let Some(container) = entry.container {
        record
            .attributes
            .push(attribute("container.name", container));
    }
    record
}

/// The one record for `lost` entries before `next`.
fn lost_record(config: &Config, lost: u64, next: &Entry) -> LogRecord {
    let mut record = new_record(
        next.realtime_usec,
        Some(4),
        format!("{lost} journal entries were lost: the journal wrapped before they were sent"),
    );
    record.attributes.push(attribute(
        "syslog.identifier",
        config.own_identifier.clone(),
    ));
    record
}
