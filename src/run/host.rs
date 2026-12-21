//! The host operations of a run that are not containerd's: mounts, the
//! hostname, and reading the image's user database.
//!
//! Like the volumes, they run `mount` and `umount` directly with their
//! arguments, never through a shell.

use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Output};

use containerd_client::types::Mount;

const MOUNTINFO: &str = "/proc/self/mountinfo";

fn failed(program: &str, output: &Output) -> io::Error {
    io::Error::other(format!(
        "{program} {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

fn run(command: &mut Command, program: &str) -> io::Result<()> {
    let output = command.output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(failed(program, &output))
    }
}

fn is_mounted(target: &Path) -> io::Result<bool> {
    let info = fs::read_to_string(MOUNTINFO)?;
    Ok(info
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .any(|mount_point| Path::new(mount_point) == target))
}

/// A tmpfs at `dir` with nothing in it: an old one is unmounted first.
pub fn mount_tmpfs_afresh(dir: &Path) -> io::Result<()> {
    if is_mounted(dir)? {
        run(Command::new("umount").arg(dir), "umount")?;
    }
    run(
        Command::new("mount")
            .args([
                "-t",
                "tmpfs",
                "-o",
                "nodev,nosuid,noexec,mode=0700",
                "tmpfs",
            ])
            .arg(dir),
        "mount",
    )
}

/// The host's name, which the container's own UTS namespace starts with.
pub fn hostname() -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is valid for its length.
    let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if result != 0 {
        return "localhost".to_string();
    }
    let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..end]).into_owned()
}

/// Mounts a snapshot's mounts read-only at `target`, in order.
fn mount_snapshot(mounts: &[Mount], target: &Path) -> io::Result<()> {
    for mount in mounts {
        let mut options: Vec<&str> = mount.options.iter().map(String::as_str).collect();
        options.push("ro");
        let mut command = Command::new("mount");
        if mount.r#type == "bind" {
            if !options.iter().any(|o| *o == "bind" || *o == "rbind") {
                options.push("bind");
            }
        } else {
            command.args(["-t", &mount.r#type]);
        }
        command
            .args(["-o", &options.join(",")])
            .arg(&mount.source)
            .arg(target);
        run(&mut command, "mount")?;
    }
    Ok(())
}

/// `/etc/passwd` and `/etc/group` of a snapshot's file system, mounted
/// read-only at `probe` just long enough to read them. Either is `None` when
/// the image has none, or when it points outside its own file system.
pub fn read_user_database(
    mounts: &[Mount],
    probe: &Path,
) -> io::Result<(Option<String>, Option<String>)> {
    fs::create_dir_all(probe)?;
    mount_snapshot(mounts, probe)?;
    let passwd = read_inside(probe, "etc/passwd");
    let group = read_inside(probe, "etc/group");
    // Lazily: nothing else uses the probe, and a stuck unmount must not
    // keep the container from starting.
    run(Command::new("umount").arg("-l").arg(probe), "umount")?;
    Ok((passwd, group))
}

/// A file of the image, unless its path leaves the image (a symlink to an
/// absolute path would be read from the host).
fn read_inside(root: &Path, relative: &str) -> Option<String> {
    let root = fs::canonicalize(root).ok()?;
    let path = fs::canonicalize(root.join(relative)).ok()?;
    if !path.starts_with(&root) {
        return None;
    }
    let mut text = String::new();
    fs::File::open(path)
        .ok()?
        .take(1 << 20)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn the_hostname_is_not_empty() {
        assert!(!hostname().is_empty());
    }

    #[test]
    fn a_file_inside_the_image_is_read() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("etc")).unwrap();
        fs::write(dir.path().join("etc/passwd"), "root:x:0:0::/root:/bin/sh\n").unwrap();
        assert!(
            read_inside(dir.path(), "etc/passwd")
                .unwrap()
                .starts_with("root")
        );
        assert_eq!(read_inside(dir.path(), "etc/group"), None);
    }

    #[test]
    fn a_link_out_of_the_image_is_not_followed() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("shadow"), "secret").unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("etc")).unwrap();
        symlink(outside.path().join("shadow"), dir.path().join("etc/passwd")).unwrap();
        assert_eq!(read_inside(dir.path(), "etc/passwd"), None);
    }

    #[test]
    fn a_link_inside_the_image_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("etc")).unwrap();
        fs::create_dir_all(dir.path().join("usr/etc")).unwrap();
        fs::write(dir.path().join("usr/etc/group"), "root:x:0:\n").unwrap();
        symlink("../usr/etc/group", dir.path().join("etc/group")).unwrap();
        assert_eq!(read_inside(dir.path(), "etc/group").unwrap(), "root:x:0:\n");
    }
}
