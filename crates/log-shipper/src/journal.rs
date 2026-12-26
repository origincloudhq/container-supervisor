//! Reading the journal, through `journalctl`'s export format.
//!
//! Each read is one `journalctl` without `--follow`, ended as soon as the
//! caller has enough: nothing holds journal files open, or entries in memory,
//! while nothing is sent.

use std::io::{self, BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::position::Position;

/// Of a field, this much is kept. journald takes fields of many megabytes.
const MAX_FIELD: usize = 64 * 1024;

/// The fields asked of `journalctl`, besides the ones it always gives.
const FIELDS: &str =
    "MESSAGE,PRIORITY,SYSLOG_IDENTIFIER,_TRANSPORT,CONTAINER_STREAM,CONTAINER_NAME";

/// One journal entry, as far as it is shipped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub cursor: String,
    pub sequence: String,
    pub seqnum: u64,
    /// Microseconds since the Unix epoch.
    pub realtime_usec: u64,
    /// The syslog priority, 0 (emergency) to 7 (debug).
    pub priority: Option<u8>,
    pub identifier: Option<String>,
    /// How the entry reached journald (`journal`, `stdout`, `kernel`, …).
    pub transport: Option<String>,
    /// The `CONTAINER_STREAM` field.
    pub stream: Option<String>,
    /// The `CONTAINER_NAME` field.
    pub container: Option<String>,
    pub message: Vec<u8>,
}

impl Entry {
    pub fn position(&self) -> Position {
        Position {
            cursor: self.cursor.clone(),
            sequence: self.sequence.clone(),
            seqnum: self.seqnum,
        }
    }
}

/// Where entries come from.
pub trait Source: Send {
    /// Hands `visit` the entries after `after` (all there are without one),
    /// oldest first, until there are no more or it answers `false`. An entry
    /// that was lost since `after` is skipped over.
    fn read(
        &mut self,
        after: Option<&Position>,
        visit: &mut dyn FnMut(Entry) -> bool,
    ) -> io::Result<()>;

    /// Has everything that was logged so far written, before the last read.
    fn sync(&mut self) {}
}

/// The journal of this machine.
pub struct Journalctl {
    program: PathBuf,
    args: Vec<String>,
}

impl Default for Journalctl {
    fn default() -> Self {
        Self::new("journalctl")
    }
}

impl Journalctl {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Journalctl {
            program: program.into(),
            args: Vec::new(),
        }
    }

    /// Further arguments of every read, such as `--directory=…`.
    pub fn with_args(mut self, args: impl IntoIterator<Item = String>) -> Self {
        self.args.extend(args);
        self
    }
}

impl Source for Journalctl {
    fn read(
        &mut self,
        after: Option<&Position>,
        visit: &mut dyn FnMut(Entry) -> bool,
    ) -> io::Result<()> {
        let mut command = Command::new(&self.program);
        command
            .args(["--output=export", "--quiet", "--all"])
            .arg(format!("--output-fields={FIELDS}"))
            .args(&self.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Not --after-cursor: what it skips when the cursor's entry is gone
        // differs between versions. The entry is skipped here by its number.
        if let Some(after) = after.filter(|after| !after.cursor.is_empty()) {
            command.arg(format!("--cursor={}", after.cursor));
        }
        let mut child = command.spawn()?;
        let mut out = BufReader::new(child.stdout.take().expect("a piped stdout"));
        let mut enough = false;
        let result = loop {
            match read_entry(&mut out) {
                Ok(None) => break Ok(()),
                Ok(Some(entry)) => {
                    let done = after.is_some_and(|after| {
                        entry.sequence == after.sequence && entry.seqnum <= after.seqnum
                    });
                    if !done && !visit(entry) {
                        enough = true;
                        break Ok(());
                    }
                }
                Err(error) => break Err(error),
            }
        };
        if enough || result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        if !enough && result.is_ok() && !status.success() {
            return Err(io::Error::other(format!("journalctl failed: {status}")));
        }
        result
    }

    fn sync(&mut self) {
        // Without it the last lines may still be in journald's socket. A
        // failure costs at most those.
        let _ = Command::new(&self.program)
            .arg("--sync")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Reads up to and including the next `delimiter`, keeping at most
/// [`MAX_FIELD`] bytes. `false` at the end of the input.
fn read_capped(input: &mut impl BufRead, delimiter: u8, kept: &mut Vec<u8>) -> io::Result<bool> {
    loop {
        let buffer = input.fill_buf()?;
        if buffer.is_empty() {
            return Ok(false);
        }
        let end = buffer.iter().position(|&byte| byte == delimiter);
        let part = &buffer[..end.unwrap_or(buffer.len())];
        let room = MAX_FIELD.saturating_sub(kept.len());
        kept.extend_from_slice(&part[..part.len().min(room)]);
        let used = end.map_or(buffer.len(), |end| end + 1);
        input.consume(used);
        if end.is_some() {
            return Ok(true);
        }
    }
}

/// One entry of the export format: `NAME=value\n` lines, or for a binary
/// value `NAME\n`, its length as 64 bits little-endian, the value and `\n`;
/// an empty line ends the entry. `None` at the end, a cut-off entry included.
fn read_entry(input: &mut impl BufRead) -> io::Result<Option<Entry>> {
    let mut entry = Entry::default();
    loop {
        let mut line = Vec::new();
        if !read_capped(input, b'\n', &mut line)? {
            return Ok(None);
        }
        if line.is_empty() {
            if entry.cursor.is_empty() {
                continue;
            }
            return Ok(Some(entry));
        }
        let (name, value) = match line.iter().position(|&byte| byte == b'=') {
            Some(at) => {
                let value = line.split_off(at + 1);
                line.pop();
                (line, value)
            }
            None => {
                let mut length = [0u8; 8];
                if !filled(input.read_exact(&mut length))? {
                    return Ok(None);
                }
                let length = u64::from_le_bytes(length);
                let mut value = Vec::new();
                let kept = length.min(MAX_FIELD as u64);
                input.by_ref().take(kept).read_to_end(&mut value)?;
                io::copy(&mut input.by_ref().take(length - kept), &mut io::sink())?;
                let mut newline = [0u8; 1];
                if !filled(input.read_exact(&mut newline))? {
                    return Ok(None);
                }
                (line, value)
            }
        };
        set(&mut entry, &name, value);
    }
}

/// `false` if the input ended first.
fn filled(result: io::Result<()>) -> io::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

fn set(entry: &mut Entry, name: &[u8], value: Vec<u8>) {
    let text = || String::from_utf8_lossy(&value).into_owned();
    match name {
        b"__CURSOR" => {
            entry.cursor = text();
            // `s=<sequence>;i=<number in hex>;…`, also where journalctl gives
            // no __SEQNUM of its own.
            for part in entry.cursor.split(';') {
                if let Some(sequence) = part.strip_prefix("s=") {
                    entry.sequence = sequence.to_string();
                } else if let Some(number) = part.strip_prefix("i=") {
                    entry.seqnum = u64::from_str_radix(number, 16).unwrap_or(0);
                }
            }
        }
        b"__REALTIME_TIMESTAMP" => entry.realtime_usec = text().parse().unwrap_or(0),
        b"PRIORITY" => entry.priority = text().parse().ok().filter(|&p| p <= 7),
        b"SYSLOG_IDENTIFIER" => entry.identifier = Some(text()),
        b"_TRANSPORT" => entry.transport = Some(text()),
        b"CONTAINER_STREAM" => entry.stream = Some(text()),
        b"CONTAINER_NAME" => entry.container = Some(text()),
        b"MESSAGE" => entry.message = value,
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn export(seqnum: u64, message: &str) -> Vec<u8> {
        format!(
            "__CURSOR=s=aa;i={seqnum:x};b=bb\n__REALTIME_TIMESTAMP=5\nPRIORITY=4\n\
             SYSLOG_IDENTIFIER=kernel\n_TRANSPORT=kernel\nMESSAGE={message}\n\n"
        )
        .into_bytes()
    }

    #[test]
    fn entries_with_text_and_binary_values_are_read() {
        let mut input = export(26, "a=b");
        input.extend_from_slice(b"__CURSOR=s=aa;i=1b\nMESSAGE\n");
        input.extend_from_slice(&5u64.to_le_bytes());
        input.extend_from_slice(b"x\n\n\xffy\nCONTAINER_STREAM=stderr\nCONTAINER_NAME=proxy\n\n");
        // Cut off in the middle: not an entry.
        input.extend_from_slice(b"__CURSOR=s=aa;i=1c\nMESSAGE\n\x09\0\0");
        let mut input = input.as_slice();
        let first = read_entry(&mut input).unwrap().unwrap();
        assert_eq!(
            (first.seqnum, first.sequence.as_str(), first.priority),
            (26, "aa", Some(4))
        );
        assert_eq!(first.message, b"a=b");
        assert_eq!(first.transport.as_deref(), Some("kernel"));
        let second = read_entry(&mut input).unwrap().unwrap();
        assert_eq!(second.message, b"x\n\n\xffy");
        assert_eq!(second.stream.as_deref(), Some("stderr"));
        assert_eq!(second.container.as_deref(), Some("proxy"));
        assert_eq!(read_entry(&mut input).unwrap(), None);
    }

    #[test]
    fn a_huge_field_is_cut_and_the_next_entry_is_whole() {
        let mut input = export(1, &"m".repeat(3 * MAX_FIELD));
        input.extend_from_slice(b"__CURSOR=s=aa;i=2\nCOREDUMP\n");
        input.extend_from_slice(&(4 * MAX_FIELD as u64).to_le_bytes());
        input.extend(vec![0u8; 4 * MAX_FIELD]);
        input.extend_from_slice(b"\n\n");
        input.extend(export(3, "after"));
        let mut input = input.as_slice();
        let first = read_entry(&mut input).unwrap().unwrap();
        assert!(first.message.len() <= MAX_FIELD);
        assert_eq!(read_entry(&mut input).unwrap().unwrap().seqnum, 2);
        assert_eq!(read_entry(&mut input).unwrap().unwrap().message, b"after");
    }

    /// A stand-in for journalctl that records its arguments.
    fn fake(dir: &std::path::Path, then: &str) -> PathBuf {
        let data = dir.join("export");
        let mut bytes = export(1, "one");
        bytes.extend(export(2, "two"));
        bytes.extend(export(3, "three"));
        std::fs::write(&data, bytes).unwrap();
        let program = dir.join("journalctl");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\ncat '{}'\n{then}\n",
                dir.join("args").display(),
                data.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    #[test]
    fn a_read_starts_after_the_position_and_stops_when_told() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journalctl::new(fake(dir.path(), ""));
        let after = Position {
            cursor: "s=aa;i=1".into(),
            sequence: "aa".into(),
            seqnum: 1,
        };
        let mut seen = Vec::new();
        journal
            .read(Some(&after), &mut |entry| {
                seen.push(entry.seqnum);
                false
            })
            .unwrap();
        assert_eq!(seen, [2]);
        let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert!(args.contains("--cursor=s=aa;i=1"), "{args}");
        assert!(!args.contains("--follow"), "{args}");
    }

    #[test]
    fn a_failing_journalctl_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journalctl::new(fake(dir.path(), "exit 1"));
        assert!(journal.read(None, &mut |_| true).is_err());
    }
}
