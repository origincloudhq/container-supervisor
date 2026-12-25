//! Reading the journal of the machine the test runs on, through journalctl.

use std::os::unix::net::UnixDatagram;
use std::thread;
use std::time::Duration;

use origin_log_shipper::{Entry, Journalctl, Position, Source};

fn read(journal: &mut Journalctl, after: Option<&Position>, identifier: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    journal
        .read(after, &mut |entry| {
            if entry.identifier.as_deref() == Some(identifier) {
                entries.push(entry);
            }
            true
        })
        .unwrap();
    entries
}

#[test]
#[ignore = "needs journald, and the right to read what is written to it"]
fn entries_written_to_journald_are_read_from_a_position_on() {
    let identifier = format!("origin-log-shipper-test-{}", std::process::id());
    let socket = UnixDatagram::unbound().unwrap();
    let log = |message: &str| {
        let entry = format!(
            "MESSAGE={message}\nPRIORITY=6\nSYSLOG_IDENTIFIER={identifier}\n\
             CONTAINER_STREAM=stdout\n"
        );
        socket
            .send_to(entry.as_bytes(), "/run/systemd/journal/socket")
            .unwrap();
    };
    let mut journal = Journalctl::default().with_args([format!("--identifier={identifier}")]);
    log("one");
    log("two");
    let mut first = Vec::new();
    for _ in 0..50 {
        thread::sleep(Duration::from_millis(100));
        journal.sync();
        first = read(&mut journal, None, &identifier);
        if first.len() == 2 {
            break;
        }
    }
    assert_eq!(first.len(), 2, "{first:?}");
    let one = &first[0];
    assert_eq!(one.message, b"one");
    assert_eq!(one.priority, Some(6));
    assert_eq!(one.stream.as_deref(), Some("stdout"));
    assert_eq!(one.transport.as_deref(), Some("journal"));
    assert!(one.seqnum > 0 && one.realtime_usec > 0 && !one.sequence.is_empty());

    // From the first one on: the second, and not the first again.
    let rest = read(&mut journal, Some(&one.position()), &identifier);
    assert_eq!(rest.len(), 1, "{rest:?}");
    assert_eq!(rest[0].message, b"two");
    assert!(read(&mut journal, Some(&rest[0].position()), &identifier).is_empty());

    // A position whose entry is gone: what follows it is still read.
    let gone = Position {
        cursor: one.cursor.replace(
            &format!(";i={:x};", one.seqnum),
            &format!(";i={:x};", one.seqnum - 1),
        ),
        sequence: one.sequence.clone(),
        seqnum: one.seqnum - 1,
    };
    assert_eq!(read(&mut journal, Some(&gone), &identifier).len(), 2);
}
