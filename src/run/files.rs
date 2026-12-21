//! The block's `files`, and what the launcher reads.
//!
//! They are written to a tmpfs under `/run` that the supervisor mounts, so
//! that neither an inline content nor a secret reaches the state partition,
//! and bound into the container. The tmpfs is made afresh for each start.
//! Objects are downloaded onto it first ([`crate::objects`]). A secret or
//! object file belongs to the user and group the container runs as.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, chown};
use std::path::{Path, PathBuf};

use super::host;
use super::spec::Bind;
use super::user::ResolvedUser;
use crate::config::model::{File, FileSource};
use crate::launch;
use crate::objects::{file_path, names_objects};
use crate::secrets::Secrets;

/// The launcher's status file in the tmpfs.
const STATUS: &str = "launcher-status";
/// How much of what the launcher said is read.
const MAX_STATUS: u64 = 1024;

/// An empty tmpfs at `dir`, mounted anew.
pub fn make_tmpfs(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    host::mount_tmpfs_afresh(dir)
}

/// Writes the files and, for secret `env` values, the launcher's into the
/// tmpfs at `dir`, and answers the binds that put them in place. `launcher`
/// is the supervisor's binary. The tmpfs is made here, unless the block names
/// objects: then it is made already and holds their downloads.
pub fn prepare(
    dir: &Path,
    files: &[File],
    secrets: &Secrets,
    user: &ResolvedUser,
    launcher: &Path,
) -> io::Result<Vec<Bind>> {
    if files.is_empty() && secrets.env.is_empty() {
        return Ok(Vec::new());
    }
    if !names_objects(files) {
        make_tmpfs(dir)?;
    }
    let mut binds = write_files(dir, files, secrets, user)?;
    if !secrets.env.is_empty() {
        binds.extend(write_launcher(dir, secrets, user, launcher)?);
    }
    Ok(binds)
}

/// A new file with `content`, `mode` and, if given, an owner.
fn write(path: &Path, content: &[u8], mode: u32, owner: Option<&ResolvedUser>) -> io::Result<()> {
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    out.write_all(content)?;
    out.flush()?;
    give(path, mode, owner)
}

/// Sets a file's owner, if given, and its mode.
fn give(path: &Path, mode: u32, owner: Option<&ResolvedUser>) -> io::Result<()> {
    if let Some(user) = owner {
        chown(path, Some(user.uid), Some(user.gid))?;
    }
    // Last: a change of owner clears the set-id bits, and the umask must not
    // have narrowed the mode that was asked for.
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

fn bind(source: PathBuf, destination: &str, read_only: bool) -> Bind {
    Bind {
        source: source.to_string_lossy().into_owned(),
        destination: destination.to_string(),
        read_only,
    }
}

/// Writes `files` into `dir`, one per index, and answers their binds. An
/// object is there already, and gets its owner and mode.
pub fn write_files(
    dir: &Path,
    files: &[File],
    secrets: &Secrets,
    user: &ResolvedUser,
) -> io::Result<Vec<Bind>> {
    let mut binds = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let path = file_path(dir, index);
        match &file.source {
            FileSource::Content(content) => write(&path, content.as_bytes(), file.mode, None)?,
            FileSource::Secret(_) => {
                let payload = secrets
                    .files
                    .iter()
                    .find(|(fetched, _)| *fetched == index)
                    .map(|(_, payload)| payload.expose())
                    .ok_or_else(|| {
                        io::Error::other(format!("files[{index}]'s secret was not fetched"))
                    })?;
                write(&path, payload, file.mode, Some(user))?;
            }
            FileSource::Object(_) => give(&path, file.mode, Some(user))?,
        }
        binds.push(bind(path, &file.path, true));
    }
    Ok(binds)
}

/// The values and the status file, both the container user's alone, and the
/// binds of the launcher.
fn write_launcher(
    dir: &Path,
    secrets: &Secrets,
    user: &ResolvedUser,
    launcher: &Path,
) -> io::Result<Vec<Bind>> {
    let (env, status) = (dir.join("env"), dir.join(STATUS));
    write(&env, &launch::encode_env(&secrets.env), 0o400, Some(user))?;
    write(&status, b"", 0o600, Some(user))?;
    Ok(vec![
        bind(launcher.to_path_buf(), launch::LAUNCHER, true),
        bind(env, launch::ENV_FILE, true),
        bind(status, launch::STATUS_FILE, false),
    ])
}

/// Why the launcher could not run the command, if it could not.
pub fn launcher_failure(dir: &Path) -> Option<String> {
    let mut said = Vec::new();
    fs::File::open(dir.join(STATUS))
        .ok()?
        .take(MAX_STATUS)
        .read_to_end(&mut said)
        .ok()?;
    // The container can write the file: keep it to one plain line.
    let said: String = String::from_utf8_lossy(&said)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    (!said.is_empty()).then_some(said)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::{ObjectRef, SecretRef};
    use crate::secrets::Payload;
    use std::os::unix::fs::MetadataExt;

    fn file(path: &str, mode: u32, content: &str) -> File {
        File {
            path: path.to_string(),
            mode,
            source: FileSource::Content(content.to_string()),
        }
    }

    fn secret(path: &str, mode: u32) -> File {
        File {
            path: path.to_string(),
            mode,
            source: FileSource::Secret(SecretRef::new("s")),
        }
    }

    /// The user the test runs as: the one a file can be given to without root.
    fn me(dir: &Path) -> ResolvedUser {
        let metadata = fs::metadata(dir).unwrap();
        ResolvedUser {
            uid: metadata.uid(),
            gid: metadata.gid(),
            additional_gids: vec![],
            home: None,
        }
    }

    fn mode(path: &str) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn files_are_written_with_their_mode_and_bound_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Secrets {
            env: vec![],
            files: vec![(1, Payload::new(*b"\0\xffkey\n"))],
        };
        let binds = write_files(
            dir.path(),
            &[
                file("/etc/app.toml", 0o444, "a = 1\n"),
                secret("/run/k", 0o400),
            ],
            &secrets,
            &me(dir.path()),
        )
        .unwrap();
        assert_eq!(binds.len(), 2);
        assert_eq!(binds[0].destination, "/etc/app.toml");
        assert!(binds.iter().all(|bind| bind.read_only));
        assert_eq!(fs::read(&binds[0].source).unwrap(), b"a = 1\n");
        assert_eq!(mode(&binds[0].source), 0o444);
        assert_eq!(fs::read(&binds[1].source).unwrap(), b"\0\xffkey\n");
        assert_eq!(mode(&binds[1].source), 0o400);
    }

    fn object(path: &str, mode: u32) -> File {
        let bucket = "//objectstorage.origincloudapis.eu/projects/p/regions/r/buckets/b";
        File {
            path: path.to_string(),
            mode,
            source: FileSource::Object(ObjectRef::new(bucket, "k").unwrap()),
        }
    }

    #[test]
    fn a_downloaded_object_gets_its_mode_and_is_bound_read_only() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(file_path(dir.path(), 0), "downloaded").unwrap();
        let binds = write_files(
            dir.path(),
            &[object("/etc/app.conf", 0o640)],
            &Secrets::default(),
            &me(dir.path()),
        )
        .unwrap();
        assert_eq!(binds[0].destination, "/etc/app.conf");
        assert!(binds[0].read_only);
        assert_eq!(fs::read(&binds[0].source).unwrap(), b"downloaded");
        assert_eq!(mode(&binds[0].source), 0o640);
    }

    #[test]
    fn a_secret_or_object_that_was_not_fetched_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for refused in [secret("/s", 0o400), object("/o", 0o400)] {
            let result = write_files(dir.path(), &[refused], &Secrets::default(), &me(dir.path()));
            assert!(result.is_err());
        }
    }

    #[test]
    fn the_launcher_gets_the_values_and_a_status_file() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Secrets {
            env: vec![("K".to_string(), Payload::new(*b"v"))],
            files: vec![],
        };
        let binds =
            write_launcher(dir.path(), &secrets, &me(dir.path()), Path::new("/bin/sup")).unwrap();
        let destinations: Vec<(&str, bool)> = binds
            .iter()
            .map(|bind| (bind.destination.as_str(), bind.read_only))
            .collect();
        assert_eq!(
            destinations,
            [
                (launch::LAUNCHER, true),
                (launch::ENV_FILE, true),
                (launch::STATUS_FILE, false)
            ]
        );
        assert_eq!(binds[0].source, "/bin/sup");
        assert_eq!(fs::read(&binds[1].source).unwrap(), b"K=v\0");
        assert_eq!(mode(&binds[1].source), 0o400);
        assert_eq!(launcher_failure(dir.path()), None);
        fs::write(&binds[2].source, "cannot\nexecute").unwrap();
        assert_eq!(launcher_failure(dir.path()).unwrap(), "cannot execute");
    }

    #[test]
    fn no_files_need_no_tmpfs() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("files");
        let binds = prepare(
            &missing,
            &[],
            &Secrets::default(),
            &me(dir.path()),
            Path::new("/bin/sup"),
        )
        .unwrap();
        assert_eq!(binds, vec![]);
        assert!(!missing.exists());
    }
}
