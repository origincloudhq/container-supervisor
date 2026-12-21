//! The block's inline `files`.
//!
//! They are written, with their `mode`, to a tmpfs under `/run` that the
//! supervisor mounts, so that their content never reaches the state
//! partition, and each is bound read-only at its `path`. The tmpfs is made
//! afresh for each start.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use super::host;
use super::spec::Bind;
use crate::config::model::{File, FileSource};

/// Empties the tmpfs at `dir` (mounting it first if it is not mounted), then
/// writes the files and answers the binds that put them in place.
pub fn prepare(dir: &Path, files: &[File]) -> io::Result<Vec<Bind>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(dir)?;
    host::mount_tmpfs_afresh(dir)?;
    write_files(dir, files)
}

/// Writes `files` into `dir`, one per index, and answers their binds.
pub fn write_files(dir: &Path, files: &[File]) -> io::Result<Vec<Bind>> {
    let mut binds = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let FileSource::Content(content) = &file.source else {
            return Err(io::Error::other(format!(
                "files[{index}] is not inline content, not supported yet"
            )));
        };
        let path = dir.join(format!("file-{index}"));
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(file.mode)
            .open(&path)?;
        out.write_all(content.as_bytes())?;
        out.flush()?;
        // The umask must not have narrowed the mode that was asked for.
        fs::set_permissions(&path, fs::Permissions::from_mode(file.mode))?;
        binds.push(Bind {
            source: path.to_string_lossy().into_owned(),
            destination: file.path.clone(),
            read_only: true,
        });
    }
    Ok(binds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::SecretRef;

    fn file(path: &str, mode: u32, content: &str) -> File {
        File {
            path: path.to_string(),
            mode,
            source: FileSource::Content(content.to_string()),
        }
    }

    #[test]
    fn files_are_written_with_their_mode_and_bound_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let binds = write_files(
            dir.path(),
            &[
                file("/etc/app.toml", 0o444, "a = 1\n"),
                file("/run/k", 0o600, "k"),
            ],
        )
        .unwrap();
        assert_eq!(binds.len(), 2);
        assert_eq!(binds[0].destination, "/etc/app.toml");
        assert!(binds.iter().all(|bind| bind.read_only));
        let first = Path::new(&binds[0].source);
        assert_eq!(fs::read_to_string(first).unwrap(), "a = 1\n");
        assert_eq!(
            fs::metadata(first).unwrap().permissions().mode() & 0o777,
            0o444
        );
        let second = Path::new(&binds[1].source);
        assert_eq!(
            fs::metadata(second).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn a_file_that_is_not_inline_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let secret = File {
            path: "/s".into(),
            mode: 0o400,
            source: FileSource::Secret(SecretRef::new("s")),
        };
        assert!(write_files(dir.path(), &[secret]).is_err());
    }

    #[test]
    fn no_files_need_no_tmpfs() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("files");
        assert_eq!(prepare(&missing, &[]).unwrap(), vec![]);
        assert!(!missing.exists());
    }
}
