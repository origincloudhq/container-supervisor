//! The container run against a real containerd.
//!
//! Needs root, containerd with runc on `/run/containerd/containerd.sock`,
//! and a registry to pull from, so it is ignored by default; CI installs
//! containerd and runs it with `cargo test --test containerd -- --ignored`,
//! naming its socket in `ORIGIN_TEST_CONTAINERD_SOCKET` (the OS's own socket
//! when that is not set).
//!
//! The image is a public mirror of Docker's `busybox`, pulled by tag first
//! and then by the digest the tag resolved to.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use origin_container_supervisor::clock::SystemClock;
use origin_container_supervisor::config::model::{
    ContainerConfig, EnvValue, File, FileSource, ImageRef, RestartPolicy, User, VolumeMount,
};
use origin_container_supervisor::console::Console;
use origin_container_supervisor::image::containerd::{ContainerdPuller, SOCKET};
use origin_container_supervisor::image::record::DigestRecord;
use origin_container_supervisor::image::{PinnedImage, ensure_image};
use origin_container_supervisor::run::output::{Journal, JournalAndConsole};
use origin_container_supervisor::run::{RunPaths, run_container};
use origin_container_supervisor::supervise::Shutdown;

fn socket() -> String {
    std::env::var("ORIGIN_TEST_CONTAINERD_SOCKET").unwrap_or_else(|_| SOCKET.to_string())
}

const REGISTRY: &str = "public.ecr.aws";
const REPOSITORY: &str = "docker/library/busybox";
const TAG: &str = "1.36";

fn image_ref(tag: Option<&str>, digest: Option<&str>) -> ImageRef {
    ImageRef {
        registry: REGISTRY.to_string(),
        repository: REPOSITORY.to_string(),
        tag: tag.map(str::to_string),
        digest: digest.map(str::to_string),
    }
}

fn container(image: ImageRef) -> ContainerConfig {
    ContainerConfig {
        image,
        command: None,
        args: None,
        env: BTreeMap::new(),
        files: Vec::new(),
        volume_mounts: Vec::new(),
        working_dir: None,
        user: None,
        restart_policy: RestartPolicy::Never,
        registry_credentials: None,
    }
}

fn pull(image: &ImageRef, state: &Path, console: &Console) -> PinnedImage {
    let mut puller = ContainerdPuller::new(socket()).expect("a runtime");
    ensure_image(
        image,
        &mut puller,
        &DigestRecord::new(state),
        &SystemClock::new(),
        console,
    )
}

struct Run {
    code: u32,
    journal: Vec<String>,
    console: String,
}

/// Runs `config` and collects what reached journald (a socket of the test's
/// own) and the console.
fn run(config: &ContainerConfig, image: &PinnedImage, paths: &RunPaths, dir: &Path) -> Run {
    let console = Console::new(1 << 20);
    let socket = dir.join("journal");
    let _ = fs::remove_file(&socket);
    let server = UnixDatagram::bind(&socket).unwrap();
    server
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let sink = Arc::new(JournalAndConsole::new(
        Journal::new(&socket, "origin-container").unwrap(),
        console.clone(),
    ));

    let code = run_container(config, image, paths, sink, &console, &Shutdown::new())
        .expect("the container runs");

    let mut journal = Vec::new();
    let mut buffer = vec![0u8; 64 * 1024];
    while let Ok(n) = server.recv(&mut buffer) {
        journal.push(String::from_utf8_lossy(&buffer[..n]).into_owned());
    }
    let mut written = Vec::new();
    console.drain_into(&mut written).unwrap();
    Run {
        code,
        journal,
        console: String::from_utf8(written).unwrap(),
    }
}

fn paths(dir: &Path) -> RunPaths {
    RunPaths {
        socket: socket().into(),
        files: dir.join("files"),
        io: dir.join("io"),
        probe: dir.join("probe"),
        volumes: dir.join("volumes"),
        ..RunPaths::default()
    }
}

#[test]
#[ignore = "needs root, containerd and a registry"]
fn runs_the_container_by_tag_and_by_digest() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths(dir.path());
    let setup = Console::new(1 << 20);

    // A volume, as the volumes part leaves it.
    fs::create_dir_all(paths.volumes.join("vol-test")).unwrap();
    fs::write(paths.volumes.join("vol-test/hello"), "from the volume\n").unwrap();
    // Writable by anyone, so that only the read-only mount refuses a write:
    // the permission check comes before it.
    fs::set_permissions(
        paths.volumes.join("vol-test/hello"),
        fs::Permissions::from_mode(0o666),
    )
    .unwrap();

    let by_tag = pull(
        &image_ref(Some(TAG), None),
        &dir.path().join("state"),
        &setup,
    );
    let digest = by_tag.pinned.digest().expect("pinned").to_string();

    let mut config = container(image_ref(Some(TAG), None));
    config.command = Some(vec!["/bin/sh".into(), "-c".into()]);
    config.args = Some(vec![
        [
            "echo \"greeting=$GREETING image=$FROM_IMAGE_OR_BLOCK\"",
            "echo to-stderr >&2",
            "echo \"cwd=$(pwd) uid=$(id -u) gid=$(id -g)\"",
            "echo \"netns=$(readlink /proc/self/ns/net)\"",
            "echo \"file=$(cat /etc/origin-test.conf)\"",
            "(echo more >> /etc/origin-test.conf) 2>&1 | sed 's/^/write: /'",
            "echo \"volume=$(cat /data/hello)\"",
            "(echo more >> /data/hello) 2>&1 | sed 's/^/volume write: /'",
            "test -s /etc/resolv.conf && echo resolv=yes",
            "exit 7",
        ]
        .join("\n"),
    ]);
    config
        .env
        .insert("GREETING".to_string(), EnvValue::Plain("hello".to_string()));
    config.working_dir = Some("/tmp".to_string());
    config.user = Some(User {
        uid: 1000,
        gid: Some(1000),
    });
    config.files = vec![File {
        path: "/etc/origin-test.conf".to_string(),
        // Writable by anyone, so that only the read-only mount refuses.
        mode: 0o666,
        source: FileSource::Content("inline content".to_string()),
    }];
    config.volume_mounts = vec![VolumeMount {
        volume: "//pvs.origincloudapis.eu/projects/p/zones/z/volumes/vol-test".to_string(),
        mount_path: "/data".to_string(),
        read_only: true,
    }];

    let first = run(&config, &by_tag, &paths, dir.path());
    assert_eq!(first.code, 7, "{}", first.console);

    let host_netns = fs::read_link("/proc/self/ns/net").unwrap();
    let journal = first.journal.join("");
    for expected in [
        "MESSAGE=greeting=hello image=\n",
        "MESSAGE=cwd=/tmp uid=1000 gid=1000\n",
        &format!("MESSAGE=netns={}\n", host_netns.display()),
        "MESSAGE=file=inline content\n",
        "MESSAGE=volume=from the volume\n",
        "MESSAGE=resolv=yes\n",
    ] {
        assert!(journal.contains(expected), "{expected:?} not in {journal}");
    }
    assert!(
        journal.contains("MESSAGE=to-stderr\nPRIORITY=3\nSYSLOG_IDENTIFIER=origin-container\nCONTAINER_STREAM=stderr\n"),
        "{journal}"
    );
    assert!(journal.contains("CONTAINER_STREAM=stdout\n"), "{journal}");
    assert!(
        journal.contains("Read-only file system"),
        "the file is not read-only: {journal}"
    );
    assert_eq!(journal.matches("Read-only file system").count(), 2);

    assert!(
        first.console.contains("stdout: greeting=hello"),
        "{}",
        first.console
    );
    assert!(
        first.console.contains("stderr: to-stderr"),
        "{}",
        first.console
    );
    assert!(
        first.console.contains("the container exited with code 7"),
        "{}",
        first.console
    );

    // By digest, with nothing but the image's own settings: a new start is
    // made from the image again, so what the last one wrote is gone.
    let by_digest = pull(
        &image_ref(None, Some(&digest)),
        &dir.path().join("state2"),
        &setup,
    );
    assert_eq!(by_digest.pinned.digest(), Some(digest.as_str()));
    let mut config = container(image_ref(None, Some(&digest)));
    config.command = Some(vec!["/bin/sh".into(), "-c".into()]);
    config.args = Some(vec![
        "test ! -e /tmp/left-behind && touch /tmp/left-behind && echo fresh".to_string(),
    ]);
    for _ in 0..2 {
        let second = run(&config, &by_digest, &paths, dir.path());
        assert_eq!(second.code, 0, "{}", second.console);
        assert!(
            second.journal.join("").contains("MESSAGE=fresh\n"),
            "{}",
            second.console
        );
    }
}
