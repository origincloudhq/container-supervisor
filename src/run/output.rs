//! The container's stdout and stderr.
//!
//! containerd's shim writes each stream into a FIFO the supervisor made.
//! One thread per stream reads it, cuts it into lines and hands every line to
//! a [`LineSink`]. The sink of the real run writes each line to journald, with
//! the stream and the container's name as fields, and to the serial console through its bounded
//! buffer, prefixed with the stream.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::config::MAIN_NAME;
use crate::console::{Console, Source};

/// A line is cut here when the container does not end it: one journal entry
/// is one datagram, and a console line is one write.
pub const MAX_LINE: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    pub fn as_str(self) -> &'static str {
        match self {
            Stream::Stdout => "stdout",
            Stream::Stderr => "stderr",
        }
    }

    fn priority(self) -> &'static str {
        match self {
            Stream::Stdout => "6",
            Stream::Stderr => "3",
        }
    }

    fn source(self) -> Source {
        match self {
            Stream::Stdout => Source::Stdout,
            Stream::Stderr => Source::Stderr,
        }
    }
}

/// Where the container's lines go.
pub trait LineSink: Send + Sync {
    fn line(&self, stream: Stream, text: &[u8]);
}

/// Cuts a byte stream into lines at `\n` (a `\r` before it goes too) and at
/// [`MAX_LINE`] bytes.
#[derive(Default)]
pub struct LineSplitter {
    pending: Vec<u8>,
}

impl LineSplitter {
    pub fn push(&mut self, bytes: &[u8], mut emit: impl FnMut(&[u8])) {
        for &byte in bytes {
            if byte == b'\n' {
                if self.pending.last() == Some(&b'\r') {
                    self.pending.pop();
                }
                emit(&self.pending);
                self.pending.clear();
            } else {
                self.pending.push(byte);
                if self.pending.len() == MAX_LINE {
                    emit(&self.pending);
                    self.pending.clear();
                }
            }
        }
    }

    /// The unfinished last line, when the stream ends.
    pub fn finish(&mut self, mut emit: impl FnMut(&[u8])) {
        if !self.pending.is_empty() {
            emit(&self.pending);
            self.pending.clear();
        }
    }
}

/// journald's native protocol: a datagram of `FIELD=value\n` lines to its
/// socket. A value without a newline needs no more.
pub struct Journal {
    socket: UnixDatagram,
    path: PathBuf,
    identifier: String,
    /// `CONTAINER_NAME` of the container's lines.
    container: String,
    failed: Mutex<Option<String>>,
}

pub const JOURNAL_SOCKET: &str = "/run/systemd/journal/socket";

impl Journal {
    pub fn new(path: impl Into<PathBuf>, identifier: &str) -> io::Result<Self> {
        Ok(Journal {
            socket: UnixDatagram::unbound()?,
            path: path.into(),
            identifier: identifier.to_string(),
            container: MAIN_NAME.to_string(),
            failed: Mutex::new(None),
        })
    }

    /// The same journal for the lines of the sidecar `name`.
    pub fn of_sidecar(mut self, name: &str) -> Self {
        self.container = name.to_string();
        self
    }

    /// The datagram for one line.
    pub fn entry(&self, stream: Stream, text: &[u8]) -> Vec<u8> {
        let mut entry = Vec::with_capacity(text.len() + 96);
        entry.extend_from_slice(b"MESSAGE=");
        entry.extend_from_slice(text);
        entry.extend_from_slice(b"\nPRIORITY=");
        entry.extend_from_slice(stream.priority().as_bytes());
        entry.extend_from_slice(b"\nSYSLOG_IDENTIFIER=");
        entry.extend_from_slice(self.identifier.as_bytes());
        entry.extend_from_slice(b"\nCONTAINER_STREAM=");
        entry.extend_from_slice(stream.as_str().as_bytes());
        entry.extend_from_slice(b"\nCONTAINER_NAME=");
        entry.extend_from_slice(self.container.as_bytes());
        entry.push(b'\n');
        entry
    }

    /// The datagram for one of the supervisor's own messages, at the
    /// priority `info`.
    pub fn message_entry(&self, text: &str) -> Vec<u8> {
        format!(
            "MESSAGE={text}\nPRIORITY=6\nSYSLOG_IDENTIFIER={}\n",
            self.identifier
        )
        .into_bytes()
    }

    /// The first error since the last call, for the console.
    pub fn take_error(&self) -> Option<String> {
        self.failed.lock().ok()?.take()
    }

    pub fn send(&self, stream: Stream, text: &[u8]) {
        self.write(&self.entry(stream, text));
    }

    /// Sends one line of the supervisor's own, which has no newline.
    pub fn send_message(&self, text: &str) {
        self.write(&self.message_entry(text));
    }

    fn write(&self, entry: &[u8]) {
        let Err(error) = self.socket.send_to(entry, &self.path) else {
            return;
        };
        if let Ok(mut failed) = self.failed.lock() {
            failed.get_or_insert_with(|| {
                format!(
                    "cannot write to journald at {}: {error}",
                    self.path.display()
                )
            });
        }
    }
}

/// journald and the serial console.
pub struct JournalAndConsole {
    journal: Journal,
    console: Console,
    reported: AtomicBool,
}

impl JournalAndConsole {
    pub fn new(journal: Journal, console: Console) -> Self {
        JournalAndConsole {
            journal,
            console,
            reported: AtomicBool::new(false),
        }
    }
}

impl LineSink for JournalAndConsole {
    fn line(&self, stream: Stream, text: &[u8]) {
        self.journal.send(stream, text);
        if let Some(error) = self.journal.take_error() {
            // Said once: the console is not for repeating it per line.
            if !self.reported.swap(true, Ordering::Relaxed) {
                self.console.supervisor(&error);
            }
        }
        self.console
            .container(stream.source(), &String::from_utf8_lossy(text));
    }
}

/// Makes the FIFO at `path` and opens it for reading. Opened read-write so
/// that it has no end of file before the shim connects; [`Reader`] ends it.
pub fn open_fifo(path: &Path) -> io::Result<File> {
    let c_path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))
        .map_err(io::Error::other)?;
    // SAFETY: a valid NUL-terminated path.
    if unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

/// A thread reading one FIFO into a sink.
pub struct Reader {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Reader {
    pub fn start(fifo: File, stream: Stream, sink: Arc<dyn LineSink>) -> Reader {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::spawn(move || read_lines(fifo, stream, &*sink, &flag));
        Reader { stop, thread }
    }

    /// Ends the reader once the FIFO is empty. Call it after the task is
    /// gone: nothing writes any more, so what is in the FIFO is all there is.
    pub fn finish(self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.thread.join();
    }
}

fn read_lines(mut fifo: File, stream: Stream, sink: &dyn LineSink, stop: &AtomicBool) {
    let mut splitter = LineSplitter::default();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let stopping = stop.load(Ordering::SeqCst);
        match fifo.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => splitter.push(&buffer[..n], |line| sink.line(stream, line)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if stopping {
                    break;
                }
                wait_readable(&fifo);
            }
            Err(_) => break,
        }
    }
    splitter.finish(|line| sink.line(stream, line));
}

/// Waits up to 100 ms for data, so that a stop is noticed.
fn wait_readable(fifo: &File) {
    let mut poll = libc::pollfd {
        fd: fifo.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut poll, 1, 100) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn lines(chunks: &[&[u8]]) -> Vec<Vec<u8>> {
        let mut splitter = LineSplitter::default();
        let mut out = Vec::new();
        for chunk in chunks {
            splitter.push(chunk, |line| out.push(line.to_vec()));
        }
        splitter.finish(|line| out.push(line.to_vec()));
        out
    }

    #[test]
    fn lines_are_cut_at_newlines_across_reads() {
        assert_eq!(
            lines(&[b"one\ntw", b"o\r\n\nthree"]),
            [&b"one"[..], b"two", b"", b"three"]
        );
        assert_eq!(lines(&[b"one\n"]), [&b"one"[..]]);
        assert!(lines(&[]).is_empty());
    }

    #[test]
    fn a_long_line_is_cut_not_dropped() {
        let long = vec![b'x'; MAX_LINE * 2 + 5];
        let out = lines(&[&long]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].len(), MAX_LINE);
        assert_eq!(out[2].len(), 5);
    }

    #[test]
    fn journal_entries_name_the_stream() {
        let journal = Journal::new("/nonexistent", "origin-container").unwrap();
        let entry = journal.entry(Stream::Stderr, b"boom");
        assert_eq!(
            String::from_utf8(entry).unwrap(),
            "MESSAGE=boom\nPRIORITY=3\nSYSLOG_IDENTIFIER=origin-container\n\
             CONTAINER_STREAM=stderr\nCONTAINER_NAME=main\n"
        );
        let entry = journal.entry(Stream::Stdout, b"hi");
        assert!(entry.ends_with(b"CONTAINER_STREAM=stdout\nCONTAINER_NAME=main\n"));
        let entry = journal.of_sidecar("proxy").entry(Stream::Stdout, b"hi");
        assert!(entry.ends_with(b"\nCONTAINER_NAME=proxy\n"));
    }

    #[test]
    fn journal_datagrams_arrive_on_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let server = UnixDatagram::bind(&path).unwrap();
        let journal = Journal::new(&path, "id").unwrap();
        journal.send(Stream::Stdout, b"hello");
        let mut buffer = [0u8; 256];
        let n = server.recv(&mut buffer).unwrap();
        assert!(buffer[..n].starts_with(b"MESSAGE=hello\n"));
        assert_eq!(journal.take_error(), None);
    }

    #[test]
    fn a_missing_journal_is_reported_once() {
        let journal = Journal::new("/nonexistent/journal", "id").unwrap();
        journal.send(Stream::Stdout, b"a");
        journal.send(Stream::Stdout, b"b");
        assert!(
            journal
                .take_error()
                .unwrap()
                .contains("/nonexistent/journal")
        );
        assert_eq!(journal.take_error(), None);
    }

    #[test]
    fn the_supervisors_messages_are_entries_of_its_own() {
        let journal = Journal::new("/nonexistent", "origin-container-supervisor").unwrap();
        assert_eq!(
            journal.message_entry("starting"),
            b"MESSAGE=starting\nPRIORITY=6\nSYSLOG_IDENTIFIER=origin-container-supervisor\n"
        );
    }

    struct Collect(Mutex<Vec<(Stream, String)>>);

    impl LineSink for Collect {
        fn line(&self, stream: Stream, text: &[u8]) {
            self.0
                .lock()
                .unwrap()
                .push((stream, String::from_utf8_lossy(text).into_owned()));
        }
    }

    #[test]
    fn a_reader_delivers_what_is_in_the_fifo_when_it_is_told_to_finish() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let fifo = open_fifo(&path).unwrap();
        let sink = Arc::new(Collect(Mutex::new(Vec::new())));
        let reader = Reader::start(fifo, Stream::Stdout, sink.clone());

        let mut writer = OpenOptions::new().write(true).open(&path).unwrap();
        writer.write_all(b"first\nsecond\nno newline").unwrap();
        drop(writer);
        reader.finish();

        let got = sink.0.lock().unwrap();
        let text: Vec<&str> = got.iter().map(|(_, line)| line.as_str()).collect();
        assert_eq!(text, ["first", "second", "no newline"]);
        assert!(got.iter().all(|(stream, _)| *stream == Stream::Stdout));
    }
}
