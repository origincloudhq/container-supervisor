//! The volumes of `volumeMounts`: wait for each one's disk, give a blank one
//! a file system, mount it.
//!
//! A container instance is launched first and its data volume attached
//! afterwards, so a volume may show up well after boot. Its virtio disk
//! carries the volume id as its serial, and udev's stock rules link it as
//! `/dev/disk/by-id/virtio-<volume id>`. [`prepare`] waits for that link,
//! looks at what is on the device and mounts it at
//! `/var/lib/origin/volumes/<volume id>`; binding it into the container is the
//! run part's job, from that path.
//!
//! Everything that touches the machine (the device, `mkfs.ext4`, `mount`) sits
//! behind [`VolumeHost`], so the decisions run in tests without root.

mod system;

#[cfg(test)]
mod tests;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::clock::Clock;
use crate::config::model::VolumeMount;
use crate::console::Console;

pub use system::SystemHost;

/// Where the volumes' disks appear.
const DEVICE_DIR: &str = "/dev/disk/by-id";
/// Where the supervisor mounts them.
pub const MOUNT_DIR: &str = "/var/lib/origin/volumes";
/// `mount -o` for every volume.
pub const MOUNT_OPTIONS: &str = "nodev,nosuid";

/// How often a missing disk is looked for.
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How often a missing disk is written to the console.
const NOTICE_INTERVAL: Duration = Duration::from_secs(30);

/// The device path of a volume: its serial in udev's by-id names.
pub fn device_path(volume_id: &str) -> PathBuf {
    Path::new(DEVICE_DIR).join(format!("virtio-{volume_id}"))
}

/// The directory a volume is mounted at.
pub fn mount_target(volume_id: &str) -> PathBuf {
    Path::new(MOUNT_DIR).join(volume_id)
}

/// The volume id of a full volume name: the segment after `volumes/`, as in
/// `//pvs.origincloudapis.eu/projects/p/zones/z/volumes/vol-1a2b3c`.
///
/// The id ends up in a device path and a mount path, so only the characters
/// of an id are accepted.
pub fn volume_id(name: &str) -> Result<&str, VolumeError> {
    let invalid = || VolumeError::InvalidName {
        name: name.to_string(),
    };
    let mut segments = name.rsplit('/');
    let id = segments.next().ok_or_else(invalid)?;
    if segments.next() != Some("volumes") {
        return Err(invalid());
    }
    let well_formed = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if well_formed { Ok(id) } else { Err(invalid()) }
}

/// What is on a device, as far as the supervisor decides on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Signature {
    /// Nothing recognisable: safe to format.
    Blank,
    Ext4,
    Xfs,
    /// Any other file system, a partition table, a RAID member, ... The text
    /// says what.
    Other(String),
}

impl Signature {
    /// Reads what `blkid -p -o export` printed. `TYPE` is a file system or
    /// another superblock, `PTTYPE` a partition table; a partition table
    /// wins, because a table with an ext4 inside is not the whole device's
    /// file system.
    pub fn from_probe(output: &str) -> Signature {
        let mut fs = None;
        let mut table = None;
        for line in output.lines() {
            match line.split_once('=') {
                Some(("TYPE", value)) => fs = Some(value.trim()),
                Some(("PTTYPE", value)) => table = Some(value.trim()),
                _ => {}
            }
        }
        match (table, fs) {
            (Some(table), _) => Signature::Other(format!("a {table} partition table")),
            (None, Some("ext4")) => Signature::Ext4,
            (None, Some("xfs")) => Signature::Xfs,
            (None, Some(other)) => Signature::Other(format!("a {other} signature")),
            (None, None) => Signature::Blank,
        }
    }
}

/// The file systems the supervisor mounts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileSystem {
    Ext4,
    Xfs,
}

impl FileSystem {
    pub fn as_str(self) -> &'static str {
        match self {
            FileSystem::Ext4 => "ext4",
            FileSystem::Xfs => "xfs",
        }
    }
}

/// The operations on the machine the volume logic needs.
pub trait VolumeHost {
    fn device_present(&self, device: &Path) -> bool;
    /// What is on the device.
    fn probe(&self, device: &Path) -> io::Result<Signature>;
    /// Creates an ext4 file system on the device.
    fn make_ext4(&self, device: &Path) -> io::Result<()>;
    /// Whether something is mounted at `target`.
    fn is_mounted(&self, target: &Path) -> io::Result<bool>;
    /// Creates `target` if needed and mounts the device there with
    /// [`MOUNT_OPTIONS`].
    fn mount(&self, device: &Path, target: &Path, fs: FileSystem) -> io::Result<()>;
}

/// A volume that is ready, to bind into the container from `path`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountedVolume {
    pub id: String,
    pub path: PathBuf,
}

#[derive(Debug)]
pub enum VolumeError {
    /// The volume's name is not a full volume name.
    InvalidName { name: String },
    /// The device has a signature the supervisor does not mount.
    Refused { id: String, found: String },
    /// A step on the machine failed.
    Failed {
        id: String,
        step: &'static str,
        error: io::Error,
    },
}

impl fmt::Display for VolumeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VolumeError::InvalidName { name } => write!(
                f,
                "volume {name:?} is not a full volume name (…/volumes/<volume id>)"
            ),
            VolumeError::Refused { id, found } => write!(
                f,
                "volume {id}: the device holds {found}, which is neither ext4 nor XFS; \
                 the supervisor mounts only those and never formats a device that has a signature"
            ),
            VolumeError::Failed { id, step, error } => {
                write!(f, "volume {id}: {step} failed: {error}")
            }
        }
    }
}

impl std::error::Error for VolumeError {}

/// Waits for every volume of `mounts`, makes sure each has a file system and
/// mounts it. Returns when all are mounted, or at the first volume that
/// cannot be used; nothing is formatted that has a signature.
pub fn prepare(
    mounts: &[VolumeMount],
    host: &impl VolumeHost,
    clock: &impl Clock,
    console: &Console,
) -> Result<Vec<MountedVolume>, VolumeError> {
    // One volume may be mounted into the container at several paths; it is
    // prepared once.
    let mut pending: Vec<(&str, &str)> = Vec::new();
    for mount in mounts {
        let id = volume_id(&mount.volume)?;
        if !pending.iter().any(|(known, _)| *known == id) {
            pending.push((id, &mount.mount_path));
        }
    }

    let mut ready = Vec::new();
    let mut last_notice: Option<Duration> = None;
    while !pending.is_empty() {
        let mut still_missing = Vec::new();
        for (id, mount_path) in pending {
            if host.device_present(&device_path(id)) {
                ready.push(prepare_one(id, host, console)?);
            } else {
                still_missing.push((id, mount_path));
            }
        }
        pending = still_missing;
        if pending.is_empty() {
            break;
        }

        let now = clock.now();
        if last_notice.is_none_or(|at| now.saturating_sub(at) >= NOTICE_INTERVAL) {
            for (id, mount_path) in &pending {
                console.supervisor(&format!("waiting for volume {id} at {mount_path}"));
            }
            last_notice = Some(now);
        }
        clock.sleep(POLL_INTERVAL);
    }
    Ok(ready)
}

fn prepare_one(
    id: &str,
    host: &impl VolumeHost,
    console: &Console,
) -> Result<MountedVolume, VolumeError> {
    let device = device_path(id);
    let target = mount_target(id);
    let failed = |step| {
        move |error| VolumeError::Failed {
            id: id.to_string(),
            step,
            error,
        }
    };
    let ready = MountedVolume {
        id: id.to_string(),
        path: target.clone(),
    };

    // A supervisor restart finds its volumes still mounted.
    if host
        .is_mounted(&target)
        .map_err(failed("checking the mount"))?
    {
        console.supervisor(&format!("volume {id} is already mounted"));
        return Ok(ready);
    }

    let fs = match host.probe(&device).map_err(failed("reading the device"))? {
        Signature::Blank => {
            console.supervisor(&format!(
                "volume {id} is blank, creating an ext4 file system"
            ));
            host.make_ext4(&device)
                .map_err(failed("creating the ext4 file system"))?;
            FileSystem::Ext4
        }
        Signature::Ext4 => FileSystem::Ext4,
        Signature::Xfs => FileSystem::Xfs,
        Signature::Other(found) => {
            return Err(VolumeError::Refused {
                id: id.to_string(),
                found,
            });
        }
    };
    host.mount(&device, &target, fs)
        .map_err(failed("mounting"))?;
    console.supervisor(&format!(
        "volume {id} mounted at {} ({})",
        target.display(),
        fs.as_str()
    ));
    Ok(ready)
}
