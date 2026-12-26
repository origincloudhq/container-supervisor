//! The serial console writer.
//!
//! Everything the supervisor says goes to the serial console (`/dev/ttyS0`):
//! it is the only place a customer can see why a container did not start.
//!
//! Two kinds of lines share the port:
//!
//! * the supervisor's own messages are never dropped: they queue without a
//!   bound (there are few of them);
//! * container output goes through a bounded buffer. What does not fit is
//!   dropped and the gap is marked (`[… 4812 bytes dropped]`), so a slow
//!   115200-baud port never blocks the container.
//!
//! Every line carries a timestamp and its source; a sidecar's lines carry its
//! name too ([`Console::named`]). [`Console`] is the handle producers hold; [`Console::pump`] is the writer loop that owns the port.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

/// Where a console line comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Supervisor,
    Stdout,
    Stderr,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Supervisor => "supervisor",
            Source::Stdout => "stdout",
            Source::Stderr => "stderr",
        }
    }
}

/// Wall-clock time for the line prefix, replaceable in tests.
pub trait Timestamps: Send + Sync {
    /// The current time as an RFC 3339 UTC timestamp.
    fn now(&self) -> String;
}

/// [`Timestamps`] from the system clock, `2026-12-21T08:00:00Z`.
pub struct SystemTimestamps;

impl Timestamps for SystemTimestamps {
    fn now(&self) -> String {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        format_unix_utc(secs)
    }
}

/// One message is one line: keep a message from forging another.
fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

/// Formats seconds since the epoch as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn format_unix_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

struct State {
    /// The supervisor's own lines; unbounded, never dropped.
    supervisor: VecDeque<String>,
    /// Container lines, already formatted, within `capacity` bytes.
    container: VecDeque<String>,
    container_bytes: usize,
    capacity: usize,
    /// Bytes of container output dropped since the gap was last marked.
    dropped: usize,
    closed: bool,
}

/// Who else hears the supervisor's own messages ([`Console::mirror`]).
enum Mirror {
    /// Not known yet: they are kept for it.
    Undecided(Vec<String>),
    Off,
    To(Box<dyn Fn(&str) + Send>),
}

/// Messages kept while the mirror is undecided.
const MAX_KEPT: usize = 100;

struct Shared {
    mirror: Mutex<Mirror>,
    state: Mutex<State>,
    wake: Condvar,
    clock: Box<dyn Timestamps>,
}

/// A handle on the console. Cloning it shares the same queues.
#[derive(Clone)]
pub struct Console {
    shared: Arc<Shared>,
    /// The sidecar this handle writes for.
    sidecar: Option<Arc<str>>,
}

impl fmt::Debug for Console {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Console")
    }
}

impl Console {
    /// A console whose container buffer holds `capacity` bytes of formatted
    /// lines.
    pub fn new(capacity: usize) -> Self {
        Self::with_timestamps(capacity, Box::new(SystemTimestamps))
    }

    pub fn with_timestamps(capacity: usize, clock: Box<dyn Timestamps>) -> Self {
        Console {
            sidecar: None,
            shared: Arc::new(Shared {
                mirror: Mutex::new(Mirror::Undecided(Vec::new())),
                state: Mutex::new(State {
                    supervisor: VecDeque::new(),
                    container: VecDeque::new(),
                    container_bytes: 0,
                    capacity,
                    dropped: 0,
                    closed: false,
                }),
                wake: Condvar::new(),
                clock,
            }),
        }
    }

    /// A handle on the same console for the sidecar `name`: its messages
    /// and its container's lines say so.
    pub fn named(&self, name: &str) -> Console {
        Console {
            shared: self.shared.clone(),
            sidecar: Some(name.into()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panicking producer must not silence the console.
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn format_line(&self, source: Source, text: &str) -> String {
        let now = self.shared.clock.now();
        let source = source.as_str();
        let mut line = match &self.sidecar {
            // `/` is in no sidecar's name: the two cannot be confused.
            Some(name) => format!("{now} {name}/{source}: {text}"),
            None => format!("{now} {source}: {text}"),
        };
        line = one_line(&line);
        line.push('\n');
        line
    }

    /// Writes one of the supervisor's own messages. It is never dropped.
    pub fn supervisor(&self, text: &str) {
        let about;
        let text = match &self.sidecar {
            Some(name) => {
                about = format!("sidecar {name}: {text}");
                about.as_str()
            }
            None => text,
        };
        let line = self.own_line(text);
        self.lock().supervisor.push_back(line);
        self.shared.wake.notify_one();
        match &mut *self.lock_mirror() {
            Mirror::Undecided(kept) if kept.len() < MAX_KEPT => kept.push(one_line(text)),
            Mirror::Undecided(_) | Mirror::Off => {}
            Mirror::To(mirror) => mirror(&one_line(text)),
        }
    }

    /// A line of the supervisor's own, whoever it is about.
    fn own_line(&self, text: &str) -> String {
        let main = Console {
            shared: self.shared.clone(),
            sidecar: None,
        };
        main.format_line(Source::Supervisor, text)
    }

    fn lock_mirror(&self) -> MutexGuard<'_, Mirror> {
        self.shared
            .mirror
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Hands the supervisor's own messages to `mirror` too, those written so
    /// far first.
    pub fn mirror(&self, mirror: impl Fn(&str) + Send + 'static) {
        let mut slot = self.lock_mirror();
        if let Mirror::Undecided(kept) = &*slot {
            kept.iter().for_each(|text| mirror(text));
        }
        *slot = Mirror::To(Box::new(mirror));
    }

    /// There is no mirror: nothing is kept for one.
    pub fn no_mirror(&self) {
        *self.lock_mirror() = Mirror::Off;
    }

    /// Writes one line of container output; it is dropped, and the gap
    /// marked, when the buffer is full.
    pub fn container(&self, source: Source, text: &str) {
        debug_assert_ne!(source, Source::Supervisor);
        let line = self.format_line(source, text);
        let mut state = self.lock();
        if state.container_bytes + line.len() > state.capacity {
            state.dropped += line.len();
            return;
        }
        state.container_bytes += line.len();
        state.container.push_back(line);
        drop(state);
        self.shared.wake.notify_one();
    }

    /// Ends [`Console::pump`] once everything queued is written.
    pub fn close(&self) {
        self.lock().closed = true;
        self.shared.wake.notify_all();
    }

    /// Takes what is queued: the supervisor's lines first, then the gap
    /// marker, then container lines. Returns `None` when nothing is queued.
    fn take(&self, state: &mut State) -> Option<String> {
        if let Some(line) = state.supervisor.pop_front() {
            return Some(line);
        }
        if state.dropped > 0 && state.container.is_empty() {
            let n = std::mem::take(&mut state.dropped);
            return Some(self.own_line(&format!("[… {n} bytes of container output dropped]")));
        }
        let line = state.container.pop_front()?;
        state.container_bytes -= line.len();
        Some(line)
    }

    /// Writes everything queued now to `out`, without waiting for more.
    pub fn drain_into(&self, out: &mut impl Write) -> io::Result<()> {
        loop {
            let Some(line) = self.take(&mut self.lock()) else {
                return out.flush();
            };
            out.write_all(line.as_bytes())?;
        }
    }

    /// The writer loop: owns the port and writes lines as they arrive until
    /// [`Console::close`]. A failing write is retried with the next line; it
    /// never takes the supervisor down.
    pub fn pump(&self, out: &mut impl Write) {
        loop {
            let line = {
                let mut state = self.lock();
                loop {
                    if let Some(line) = self.take(&mut state) {
                        break line;
                    }
                    if state.closed {
                        return;
                    }
                    state = self
                        .shared
                        .wake
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            };
            // The lock is released while the slow port is written.
            if out.write_all(line.as_bytes()).is_ok() {
                let _ = out.flush();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed;
    impl Timestamps for Fixed {
        fn now(&self) -> String {
            "T".into()
        }
    }

    fn console(capacity: usize) -> Console {
        Console::with_timestamps(capacity, Box::new(Fixed))
    }

    fn drained(c: &Console) -> String {
        let mut out = Vec::new();
        c.drain_into(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn lines_carry_timestamp_and_source() {
        let c = console(1024);
        c.supervisor("starting");
        c.container(Source::Stdout, "hello");
        c.container(Source::Stderr, "oops");
        assert_eq!(
            drained(&c),
            "T supervisor: starting\nT stdout: hello\nT stderr: oops\n"
        );
    }

    #[test]
    fn a_message_cannot_forge_a_second_line() {
        let c = console(1024);
        c.supervisor("a\nT supervisor: forged");
        assert_eq!(drained(&c), "T supervisor: a T supervisor: forged\n");
    }

    #[test]
    fn container_output_that_does_not_fit_is_dropped_and_marked() {
        // "T stdout: aaaa\n" is 15 bytes: two fit, the third and fourth do not.
        let c = console(30);
        for _ in 0..4 {
            c.container(Source::Stdout, "aaaa");
        }
        assert_eq!(
            drained(&c),
            "T stdout: aaaa\nT stdout: aaaa\n\
             T supervisor: [… 30 bytes of container output dropped]\n"
        );
        // The gap is marked once; the buffer has room again.
        c.container(Source::Stdout, "bbbb");
        assert_eq!(drained(&c), "T stdout: bbbb\n");
    }

    #[test]
    fn supervisor_messages_are_never_dropped() {
        let c = console(0);
        for i in 0..1000 {
            c.supervisor(&format!("message {i}"));
        }
        assert_eq!(drained(&c).lines().count(), 1000);
    }

    #[test]
    fn supervisor_messages_go_before_a_backlog_of_container_output() {
        let c = console(1024);
        c.container(Source::Stdout, "out");
        c.supervisor("failed to start");
        assert_eq!(
            drained(&c),
            "T supervisor: failed to start\nT stdout: out\n"
        );
    }

    #[test]
    fn pump_writes_until_closed() {
        let c = console(1024);
        let writer = c.clone();
        let handle = std::thread::spawn(move || {
            let mut out = Vec::new();
            writer.pump(&mut out);
            out
        });
        c.supervisor("one");
        c.container(Source::Stdout, "two");
        c.close();
        let out = String::from_utf8(handle.join().unwrap()).unwrap();
        assert_eq!(out, "T supervisor: one\nT stdout: two\n");
    }

    #[test]
    fn a_mirror_hears_the_supervisors_messages_from_the_first_on() {
        let c = console(1024);
        c.supervisor("before\nit");
        let heard = Arc::new(Mutex::new(Vec::new()));
        let into = heard.clone();
        c.mirror(move |text| into.lock().unwrap().push(text.to_string()));
        c.supervisor("after");
        c.container(Source::Stdout, "not the supervisor's");
        assert_eq!(*heard.lock().unwrap(), ["before it", "after"]);
    }

    #[test]
    fn a_sidecars_lines_carry_its_name() {
        let c = console(1024);
        let proxy = c.named("proxy");
        proxy.supervisor("starting");
        proxy.container(Source::Stdout, "hello");
        c.container(Source::Stdout, "main's");
        assert_eq!(
            drained(&c),
            "T supervisor: sidecar proxy: starting\nT proxy/stdout: hello\nT stdout: main's\n"
        );
    }

    #[test]
    fn timestamps_are_rfc3339_utc() {
        assert_eq!(format_unix_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_utc(1_782_000_000), "2026-06-21T00:00:00Z");
        // 2024-02-29 12:34:56 UTC, a leap day.
        assert_eq!(format_unix_utc(1_709_210_096), "2024-02-29T12:34:56Z");
    }
}
