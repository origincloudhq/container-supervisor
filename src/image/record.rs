//! The tag-to-digest record on the state partition.
//!
//! A tag is resolved once per instance, at its first pull; the digest is
//! written here and every later start of the instance, reboots included,
//! pulls that digest. The record names the tag reference it resolved, so a
//! record of another image (the block changed) is not used for this one.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Where the supervisor keeps its state on the writable partition.
pub const STATE_DIR: &str = "/var/lib/origin";
const FILE_NAME: &str = "image-digest";

/// What reading the record found.
#[derive(Debug, PartialEq, Eq)]
pub enum Recorded {
    /// The digest this tag reference resolved to.
    Digest(String),
    /// Nothing for this reference: no file, or a record of another image.
    Absent,
    /// A file that is not a record. It is not trusted; the tag is resolved
    /// again, and the console is told.
    Unreadable(String),
}

pub struct DigestRecord {
    path: PathBuf,
}

impl DigestRecord {
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        DigestRecord {
            path: state_dir.as_ref().join(FILE_NAME),
        }
    }

    /// The digest recorded for `reference`, a normalised tag reference.
    pub fn read(&self, reference: &str) -> io::Result<Recorded> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Recorded::Absent),
            // Not UTF-8: not ours.
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Ok(Recorded::Unreadable("it is not text".to_string()));
            }
            Err(error) => return Err(error),
        };
        let mut fields = text.trim_end_matches('\n').split(' ');
        match (fields.next(), fields.next(), fields.next()) {
            (Some(recorded), Some(digest), None) if is_digest(digest) => {
                if recorded == reference {
                    Ok(Recorded::Digest(digest.to_string()))
                } else {
                    Ok(Recorded::Absent)
                }
            }
            _ => Ok(Recorded::Unreadable(
                "it does not hold a reference and a digest".to_string(),
            )),
        }
    }

    /// Records that `reference` resolved to `digest`. The file is replaced
    /// atomically and synced, so a power loss leaves the old record or the
    /// new one, never half of one.
    pub fn write(&self, reference: &str, digest: &str) -> io::Result<()> {
        debug_assert!(is_digest(digest));
        let dir = self.path.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        let temporary = self.path.with_extension("tmp");
        let mut file = File::create(&temporary)?;
        writeln!(file, "{reference} {digest}")?;
        file.sync_all()?;
        fs::rename(&temporary, &self.path)?;
        // Make the rename itself durable.
        File::open(dir)?.sync_all()
    }
}

/// `sha256:` and 64 hex digits.
pub fn is_digest(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAG: &str = "docker.io/library/nginx:1.27";

    fn digest(byte: &str) -> String {
        format!("sha256:{}", byte.repeat(32))
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("origin-record-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn nothing_is_recorded_at_first() {
        let record = DigestRecord::new(scratch("first"));
        assert_eq!(record.read(TAG).unwrap(), Recorded::Absent);
    }

    #[test]
    fn a_written_digest_is_read_back_and_survives_a_new_handle() {
        let dir = scratch("roundtrip");
        DigestRecord::new(&dir).write(TAG, &digest("ab")).unwrap();
        // A reboot: a new process, the same directory.
        assert_eq!(
            DigestRecord::new(&dir).read(TAG).unwrap(),
            Recorded::Digest(digest("ab"))
        );
        assert!(!dir.join("image-digest.tmp").exists());
    }

    #[test]
    fn a_record_of_another_reference_is_not_used() {
        let dir = scratch("other");
        let record = DigestRecord::new(&dir);
        record.write(TAG, &digest("ab")).unwrap();
        assert_eq!(
            record.read("docker.io/library/nginx:latest").unwrap(),
            Recorded::Absent
        );
    }

    #[test]
    fn writing_again_replaces_the_record() {
        let dir = scratch("replace");
        let record = DigestRecord::new(&dir);
        record.write(TAG, &digest("ab")).unwrap();
        record
            .write("docker.io/acme/app:v1", &digest("cd"))
            .unwrap();
        assert_eq!(
            record.read("docker.io/acme/app:v1").unwrap(),
            Recorded::Digest(digest("cd"))
        );
        assert_eq!(record.read(TAG).unwrap(), Recorded::Absent);
    }

    #[test]
    fn a_file_that_is_not_a_record_is_unreadable() {
        for content in ["garbage", "a b c", "ref sha256:short", ""] {
            let dir = scratch("garbage");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("image-digest"), content).unwrap();
            assert!(
                matches!(
                    DigestRecord::new(&dir).read(TAG).unwrap(),
                    Recorded::Unreadable(_)
                ),
                "{content:?}"
            );
        }
    }

    #[test]
    fn digests_are_checked() {
        assert!(is_digest(&digest("ab")));
        assert!(!is_digest("sha256:abc"));
        assert!(!is_digest(&format!("sha512:{}", "ab".repeat(32))));
        assert!(!is_digest(&format!("sha256:{}", "zz".repeat(32))));
    }
}
