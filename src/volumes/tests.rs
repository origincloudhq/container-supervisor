use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io;
use std::time::Duration;

use super::system::mounted_at;
use super::*;
use crate::console::Timestamps;

struct Fixed;
impl Timestamps for Fixed {
    fn now(&self) -> String {
        "T".into()
    }
}

fn console() -> Console {
    Console::with_timestamps(1024, Box::new(Fixed))
}

fn console_text(console: &Console) -> String {
    let mut out = Vec::new();
    console.drain_into(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn mount(volume: &str, path: &str) -> VolumeMount {
    VolumeMount {
        volume: format!("//pvs.origincloudapis.eu/projects/p/zones/z/volumes/{volume}"),
        mount_path: path.to_string(),
        read_only: false,
    }
}

/// A clock that moves only when slept on. `on_sleep` runs after each sleep,
/// to let a device appear.
struct FakeClock<'a> {
    now: Cell<Duration>,
    on_sleep: Box<dyn Fn(Duration) + 'a>,
}

impl<'a> FakeClock<'a> {
    fn new(on_sleep: impl Fn(Duration) + 'a) -> Self {
        FakeClock {
            now: Cell::default(),
            on_sleep: Box::new(on_sleep),
        }
    }
}

impl Clock for FakeClock<'_> {
    fn now(&self) -> Duration {
        self.now.get()
    }

    fn sleep(&self, duration: Duration) {
        self.now.set(self.now.get() + duration);
        (self.on_sleep)(self.now.get());
    }
}

#[derive(Default)]
struct FakeHost {
    present: RefCell<HashSet<PathBuf>>,
    signatures: RefCell<HashMap<PathBuf, Signature>>,
    mounted: RefCell<HashSet<PathBuf>>,
    /// Every mutating call, in order.
    calls: RefCell<Vec<String>>,
}

impl FakeHost {
    fn with_disk(self, id: &str, signature: Signature) -> Self {
        self.attach(id, signature);
        self
    }

    fn attach(&self, id: &str, signature: Signature) {
        self.present.borrow_mut().insert(device_path(id));
        self.signatures
            .borrow_mut()
            .insert(device_path(id), signature);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }
}

impl VolumeHost for FakeHost {
    fn device_present(&self, device: &Path) -> bool {
        self.present.borrow().contains(device)
    }

    fn probe(&self, device: &Path) -> io::Result<Signature> {
        Ok(self.signatures.borrow()[device].clone())
    }

    fn make_ext4(&self, device: &Path) -> io::Result<()> {
        self.calls
            .borrow_mut()
            .push(format!("mkfs.ext4 {}", device.display()));
        self.signatures
            .borrow_mut()
            .insert(device.to_path_buf(), Signature::Ext4);
        Ok(())
    }

    fn is_mounted(&self, target: &Path) -> io::Result<bool> {
        Ok(self.mounted.borrow().contains(target))
    }

    fn mount(&self, device: &Path, target: &Path, fs: FileSystem) -> io::Result<()> {
        self.calls.borrow_mut().push(format!(
            "mount {} {} {}",
            fs.as_str(),
            device.display(),
            target.display()
        ));
        self.mounted.borrow_mut().insert(target.to_path_buf());
        Ok(())
    }
}

fn no_sleep_hook() -> FakeClock<'static> {
    FakeClock::new(|_| panic!("a present device is not waited for"))
}

#[test]
fn volume_id_is_the_segment_after_volumes() {
    for (name, id) in [
        (
            "//pvs.origincloudapis.eu/projects/p/zones/z/volumes/vol-1a2b3c",
            "vol-1a2b3c",
        ),
        ("projects/p/zones/z/volumes/vol_9", "vol_9"),
    ] {
        assert_eq!(volume_id(name).unwrap(), id);
    }
}

#[test]
fn volume_id_refuses_what_is_not_a_full_volume_name() {
    for name in [
        "",
        "vol-1",
        "volumes/",
        "projects/p/zones/z/disks/vol-1",
        "projects/p/zones/z/volumes/vol-1/extra",
        "projects/p/zones/z/volumes/../etc",
        "projects/p/zones/z/volumes/a b",
        "projects/p/zones/z/volumes/vol-1\n",
    ] {
        assert!(volume_id(name).is_err(), "{name:?}");
    }
}

#[test]
fn device_and_mount_paths_follow_the_id() {
    assert_eq!(
        device_path("vol-1a2b3c"),
        Path::new("/dev/disk/by-id/virtio-vol-1a2b3c")
    );
    assert_eq!(
        mount_target("vol-1a2b3c"),
        Path::new("/var/lib/origin/volumes/vol-1a2b3c")
    );
}

#[test]
fn signature_decision() {
    let blank = ["", "\n"];
    for output in blank {
        assert_eq!(Signature::from_probe(output), Signature::Blank);
    }
    assert_eq!(
        Signature::from_probe("DEVNAME=/dev/vdb\nTYPE=ext4\nUSAGE=filesystem\n"),
        Signature::Ext4
    );
    assert_eq!(
        Signature::from_probe("DEVNAME=/dev/vdb\nTYPE=xfs\nUSAGE=filesystem\n"),
        Signature::Xfs
    );
    for (output, found) in [
        ("TYPE=ext3\n", "a ext3 signature"),
        ("TYPE=btrfs\n", "a btrfs signature"),
        ("TYPE=swap\n", "a swap signature"),
        ("TYPE=LVM2_member\n", "a LVM2_member signature"),
        ("PTTYPE=gpt\n", "a gpt partition table"),
        // A table wins over what the probe also sees.
        ("TYPE=ext4\nPTTYPE=dos\n", "a dos partition table"),
    ] {
        assert_eq!(
            Signature::from_probe(output),
            Signature::Other(found.to_string()),
            "{output:?}"
        );
    }
}

#[test]
fn mountinfo_lookup() {
    let info = "36 25 8:1 / /var/lib/origin/volumes/vol-1 rw,nodev - ext4 /dev/vdb rw\n\
                37 25 8:2 / /var/lib/origin/volumes/vol-10 rw - xfs /dev/vdc rw\n";
    assert!(mounted_at(info, Path::new("/var/lib/origin/volumes/vol-1")));
    assert!(mounted_at(
        info,
        Path::new("/var/lib/origin/volumes/vol-10")
    ));
    assert!(!mounted_at(
        info,
        Path::new("/var/lib/origin/volumes/vol-2")
    ));
    assert!(!mounted_at(info, Path::new("/var/lib/origin/volumes")));
}

#[test]
fn a_blank_device_is_formatted_and_mounted() {
    let host = FakeHost::default().with_disk("vol-1", Signature::Blank);
    let console = console();
    let ready = prepare(
        &[mount("vol-1", "/data")],
        &host,
        &no_sleep_hook(),
        &console,
    )
    .unwrap();

    assert_eq!(
        ready,
        [MountedVolume {
            id: "vol-1".into(),
            path: mount_target("vol-1")
        }]
    );
    assert_eq!(
        host.calls(),
        [
            "mkfs.ext4 /dev/disk/by-id/virtio-vol-1",
            "mount ext4 /dev/disk/by-id/virtio-vol-1 /var/lib/origin/volumes/vol-1",
        ]
    );
    let text = console_text(&console);
    assert!(text.contains("supervisor: volume vol-1 is blank, creating an ext4 file system"));
    assert!(text.contains("volume vol-1 mounted at /var/lib/origin/volumes/vol-1 (ext4)"));
}

#[test]
fn ext4_and_xfs_are_mounted_as_they_are() {
    let host = FakeHost::default()
        .with_disk("vol-1", Signature::Ext4)
        .with_disk("vol-2", Signature::Xfs);
    prepare(
        &[mount("vol-1", "/a"), mount("vol-2", "/b")],
        &host,
        &no_sleep_hook(),
        &console(),
    )
    .unwrap();
    assert_eq!(
        host.calls(),
        [
            "mount ext4 /dev/disk/by-id/virtio-vol-1 /var/lib/origin/volumes/vol-1",
            "mount xfs /dev/disk/by-id/virtio-vol-2 /var/lib/origin/volumes/vol-2",
        ]
    );
}

#[test]
fn a_device_with_another_signature_is_refused_untouched() {
    for found in ["a gpt partition table", "a btrfs signature"] {
        let host = FakeHost::default().with_disk("vol-1", Signature::Other(found.into()));
        let error =
            prepare(&[mount("vol-1", "/d")], &host, &no_sleep_hook(), &console()).unwrap_err();
        assert!(matches!(error, VolumeError::Refused { .. }));
        let message = error.to_string();
        assert!(
            message.contains("volume vol-1") && message.contains(found),
            "{message}"
        );
        assert!(host.calls().is_empty(), "nothing formatted or mounted");
    }
}

#[test]
fn an_already_mounted_volume_is_not_mounted_again() {
    let host = FakeHost::default().with_disk("vol-1", Signature::Ext4);
    host.mounted.borrow_mut().insert(mount_target("vol-1"));
    let console = console();
    let ready = prepare(&[mount("vol-1", "/d")], &host, &no_sleep_hook(), &console).unwrap();
    assert_eq!(ready.len(), 1);
    assert!(host.calls().is_empty());
    assert!(console_text(&console).contains("volume vol-1 is already mounted"));
}

#[test]
fn a_volume_mounted_twice_in_the_block_is_prepared_once() {
    let host = FakeHost::default().with_disk("vol-1", Signature::Blank);
    let ready = prepare(
        &[mount("vol-1", "/a"), mount("vol-1", "/b")],
        &host,
        &no_sleep_hook(),
        &console(),
    )
    .unwrap();
    assert_eq!(ready.len(), 1);
    assert_eq!(host.calls().len(), 2);
}

#[test]
fn a_bad_name_is_refused_before_anything_is_touched() {
    let host = FakeHost::default().with_disk("vol-1", Signature::Blank);
    let bad = VolumeMount {
        volume: "vol-2".into(),
        mount_path: "/b".into(),
        read_only: false,
    };
    let error = prepare(
        &[mount("vol-1", "/a"), bad],
        &host,
        &no_sleep_hook(),
        &console(),
    )
    .unwrap_err();
    assert!(matches!(error, VolumeError::InvalidName { .. }));
    assert!(host.calls().is_empty());
}

#[test]
fn the_wait_loop_writes_every_30_seconds_until_the_disk_appears() {
    let host = FakeHost::default();
    // The disk is attached 70 seconds in.
    let clock = FakeClock::new(|now| {
        if now >= Duration::from_secs(70) {
            host.attach("vol-1", Signature::Ext4);
        }
    });
    let console = console();
    let ready = prepare(&[mount("vol-1", "/data")], &host, &clock, &console).unwrap();

    assert_eq!(ready.len(), 1);
    let text = console_text(&console);
    let waiting = text
        .lines()
        .filter(|line| line.ends_with("supervisor: waiting for volume vol-1 at /data"))
        .count();
    // At 0 s, 30 s and 60 s.
    assert_eq!(waiting, 3, "{text}");
    assert_eq!(clock.now(), Duration::from_secs(70));
}

#[test]
fn the_container_waits_for_every_volume() {
    let host = FakeHost::default().with_disk("vol-1", Signature::Ext4);
    let clock = FakeClock::new(|now| {
        if now >= Duration::from_secs(5) {
            host.attach("vol-2", Signature::Xfs);
        }
    });
    let console = console();
    let ready = prepare(
        &[mount("vol-1", "/a"), mount("vol-2", "/b")],
        &host,
        &clock,
        &console,
    )
    .unwrap();

    assert_eq!(ready.len(), 2);
    let text = console_text(&console);
    // Only the missing volume is waited for.
    assert!(text.contains("waiting for volume vol-2 at /b"));
    assert!(!text.contains("waiting for volume vol-1"));
}

#[test]
fn a_refusal_ends_the_wait_for_the_others() {
    let host =
        FakeHost::default().with_disk("vol-1", Signature::Other("a gpt partition table".into()));
    // vol-2 never appears; the refusal of vol-1 must not wait for it.
    let clock = FakeClock::new(|_| panic!("refused before waiting"));
    let error = prepare(
        &[mount("vol-1", "/a"), mount("vol-2", "/b")],
        &host,
        &clock,
        &console(),
    )
    .unwrap_err();
    assert!(matches!(error, VolumeError::Refused { .. }));
}
