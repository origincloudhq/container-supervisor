//! The host operations of a run that are not containerd's: mounts, the
//! hostname, and reading the image's user database.
//!
//! Like the volumes, they run `mount` and `umount` directly with their
//! arguments, never through a shell.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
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

/// The options of one `mount(8)` call, and the directory it runs in.
struct MountOptions {
    options: String,
    dir: Option<PathBuf>,
}

/// `mount(2)` takes one page of options, the final NUL included, and cuts off
/// the rest without an error.
fn page_size() -> io::Result<usize> {
    // SAFETY: sysconf only reads a value of the system.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(size).map_err(|_| io::Error::last_os_error())
}

/// Joins `options`. When they do not fit in `limit` bytes, the overlay's lower
/// directories, one per layer of the image, are named relative to the
/// directory they are all in, as containerd does for the container's own
/// mount.
fn fit_options(options: &[&str], limit: usize) -> io::Result<MountOptions> {
    let joined = options.join(",");
    if joined.len() < limit {
        return Ok(MountOptions {
            options: joined,
            dir: None,
        });
    }
    let too_long = || {
        io::Error::other("the mount's options do not fit in a page: the image has too many layers")
    };
    let lower: Vec<&Path> = options
        .iter()
        .find_map(|option| option.strip_prefix("lowerdir="))
        .ok_or_else(too_long)?
        .split(':')
        .map(Path::new)
        .collect();
    let dir = lower
        .first()
        .and_then(|first| {
            first
                .ancestors()
                .skip(1)
                .find(|dir| lower.iter().all(|path| path.starts_with(dir)))
        })
        .ok_or_else(too_long)?;
    let relative: Vec<String> = lower
        .iter()
        .filter_map(|path| path.strip_prefix(dir).ok())
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    let lowerdir = format!("lowerdir={}", relative.join(":"));
    let shortened = options
        .iter()
        .map(|&option| {
            if option.starts_with("lowerdir=") {
                lowerdir.as_str()
            } else {
                option
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    if shortened.len() < limit {
        Ok(MountOptions {
            options: shortened,
            dir: Some(dir.to_path_buf()),
        })
    } else {
        Err(too_long())
    }
}

/// Mounts a snapshot's mounts read-only at `target`, in order.
fn mount_snapshot(mounts: &[Mount], target: &Path) -> io::Result<()> {
    for mount in mounts {
        let mut options: Vec<&str> = mount.options.iter().map(String::as_str).collect();
        options.push("ro");
        let mut command = Command::new("mount");
        // util-linux otherwise hands each option to `fsconfig(2)`, which takes
        // 256 bytes for a value: `lowerdir=` with four layers is longer.
        command.env("LIBMOUNT_FORCE_MOUNT2", "always");
        if mount.r#type == "bind" {
            if !options.iter().any(|o| *o == "bind" || *o == "rbind") {
                options.push("bind");
            }
        } else {
            command.args(["-t", &mount.r#type]);
        }
        let fitted = fit_options(&options, page_size()?)?;
        if let Some(dir) = &fitted.dir {
            command.current_dir(dir);
        }
        command
            .args(["-o", &fitted.options])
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

    /// The options containerd gives for an image of `layers` layers.
    fn overlay(layers: usize) -> Vec<String> {
        let snapshots = "/var/lib/containerd/snapshots";
        let lower: Vec<String> = (1..=layers)
            .map(|layer| format!("{snapshots}/{layer}/fs"))
            .collect();
        vec![
            format!("upperdir={snapshots}/900/fs"),
            format!("lowerdir={}", lower.join(":")),
        ]
    }

    fn fit(options: &[String], limit: usize) -> io::Result<MountOptions> {
        let options: Vec<&str> = options.iter().map(String::as_str).collect();
        fit_options(&options, limit)
    }

    #[test]
    fn options_that_fit_are_left_as_they_are() {
        let options = overlay(4);
        let fitted = fit(&options, 4096).unwrap();
        assert_eq!(fitted.options, options.join(","));
        assert_eq!(fitted.dir, None);
    }

    #[test]
    fn lower_directories_beyond_a_page_are_named_from_their_parent() {
        let fitted = fit(&overlay(200), 4096).unwrap();
        assert!(fitted.options.len() < 4096);
        assert_eq!(
            fitted.dir.as_deref(),
            Some(Path::new("/var/lib/containerd/snapshots"))
        );
        // Only the lower directories change.
        assert!(
            fitted
                .options
                .starts_with("upperdir=/var/lib/containerd/snapshots/900/fs,lowerdir=1/fs:2/fs:"),
            "{}",
            fitted.options
        );
        assert!(fitted.options.ends_with(":200/fs"), "{}", fitted.options);
    }

    #[test]
    fn options_that_cannot_fit_are_refused_rather_than_cut() {
        assert!(fit(&overlay(2000), 4096).is_err());
        assert!(fit(&["a".repeat(4096)], 4096).is_err());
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
