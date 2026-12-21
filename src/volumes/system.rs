//! The real machine behind [`VolumeHost`]: `blkid`, `mkfs.ext4` and `mount`,
//! each run directly with its arguments, never through a shell.

use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

use super::{FileSystem, MOUNT_OPTIONS, Signature, VolumeHost};

const MOUNTINFO: &str = "/proc/self/mountinfo";

pub struct SystemHost;

impl VolumeHost for SystemHost {
    fn device_present(&self, device: &Path) -> bool {
        // Follows the symlink: a dangling link is not a device.
        device.exists()
    }

    fn probe(&self, device: &Path) -> io::Result<Signature> {
        // `-p` probes the device itself and ignores blkid's cache.
        let output = Command::new("blkid")
            .args(["-p", "-o", "export"])
            .arg(device)
            .output()?;
        match output.status.code() {
            Some(0) => Ok(Signature::from_probe(&String::from_utf8_lossy(
                &output.stdout,
            ))),
            // Nothing recognised.
            Some(2) => Ok(Signature::Blank),
            _ => Err(command_failed("blkid", &output)),
        }
    }

    fn make_ext4(&self, device: &Path) -> io::Result<()> {
        let output = Command::new("mkfs.ext4").arg("-q").arg(device).output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(command_failed("mkfs.ext4", &output))
        }
    }

    fn is_mounted(&self, target: &Path) -> io::Result<bool> {
        Ok(mounted_at(&fs::read_to_string(MOUNTINFO)?, target))
    }

    fn mount(&self, device: &Path, target: &Path, fs: FileSystem) -> io::Result<()> {
        fs::create_dir_all(target)?;
        let output = Command::new("mount")
            .args(["-t", fs.as_str(), "-o", MOUNT_OPTIONS])
            .arg(device)
            .arg(target)
            .output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(command_failed("mount", &output))
        }
    }
}

fn command_failed(program: &str, output: &std::process::Output) -> io::Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    io::Error::other(format!("{program} {}: {}", output.status, stderr.trim()))
}

/// Whether `mountinfo` lists a mount at `target`. The mount point is the
/// fifth field of a line.
pub(super) fn mounted_at(mountinfo: &str, target: &Path) -> bool {
    mountinfo
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .any(|mount_point| Path::new(mount_point) == target)
}
