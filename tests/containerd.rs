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
//!
//! The secrets test binds this package's binary into the container as the
//! launcher, so it must be static: run with
//! `--target x86_64-unknown-linux-musl`. It also searches containerd's root
//! directory, `ORIGIN_TEST_CONTAINERD_ROOT` or `/var/lib/containerd`.
//!
//! The private registry is the test's own ([`registry`]), with a certificate
//! containerd trusts.

#[path = "support/garbage.rs"]
mod garbage;
#[path = "support/layers.rs"]
mod layers;
#[path = "support/registry.rs"]
mod registry;

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use origin_container_supervisor::clock::SystemClock;
use origin_container_supervisor::config::model::{
    ContainerConfig, EnvValue, File, FileSource, ImageRef, ObjectRef, RestartPolicy, SecretRef,
    Sidecar, User, VolumeMount,
};
use origin_container_supervisor::console::Console;
use origin_container_supervisor::https::{Download, DownloadError, Https, HttpsError};
use origin_container_supervisor::image::containerd::{ContainerdPuller, SOCKET};
use origin_container_supervisor::image::credentials::{
    BlockCredentials, Credential, CredentialSource, Lookup,
};
use origin_container_supervisor::image::record::DigestRecord;
use origin_container_supervisor::image::reference::{Reference, Selector};
use origin_container_supervisor::image::{ImagePuller, PinnedImage, ensure_image};
use origin_container_supervisor::metadata::http::{Method, Request, Response, Transport};
use origin_container_supervisor::objects::ObjectFetcher;
use origin_container_supervisor::run::containerd::Containerd;
use origin_container_supervisor::run::output::{Journal, JournalAndConsole};
use origin_container_supervisor::run::stop::stop_container;
use origin_container_supervisor::run::{RunError, RunPaths, Sources, host, run_container};
use origin_container_supervisor::secrets::SecretFetcher;
use origin_container_supervisor::sidecars::platform::Platform;
use origin_container_supervisor::sidecars::{GRACE, Sidecars};
use origin_container_supervisor::supervise::Shutdown;
use registry::{BlobStore, Login, PASSWORD, Registry, USER};
use sha2::{Digest, Sha256};

fn socket() -> String {
    std::env::var("ORIGIN_TEST_CONTAINERD_SOCKET").unwrap_or_else(|_| SOCKET.to_string())
}

/// The secret values the stub API serves: of the `env` value, spaces, a
/// quote and a newline included, and of the file, bytes that are no text.
const ENV_PAYLOAD: &[u8] = b"origin-secret-env-5d1e a'b \"c\" $d\nsecond line";
const FILE_PAYLOAD: &[u8] = b"origin-secret-file-9b42\0\xff\n";

/// The content of the object the stub S3 serves, and the credentials it
/// wants a request signed with.
const OBJECT: &[u8] = b"origin-object-content-7c30\0\xff\n";
const S3_KEY_ID: &str = "origin-s3-key-id-e18a";
const S3_SECRET_KEY: &str = "origin-s3-secret-key-44fd";
const S3_TOKEN: &str = "origin-s3-session-token-2b96";

/// The metadata service, Secret Manager and S3.
struct Stub;

impl Transport for Stub {
    fn send(&self, request: &Request) -> io::Result<Response> {
        let credentials = "/latest/meta-data/iam/security-credentials/";
        let body = match request.method {
            Method::Put => "session".to_string(),
            Method::Get if request.path == credentials => "sa-1".to_string(),
            Method::Get if request.path.starts_with(credentials) => format!(
                r#"{{"Code":"Success","AccessKeyId":"{S3_KEY_ID}","SecretAccessKey":"{S3_SECRET_KEY}","Token":"{S3_TOKEN}"}}"#
            ),
            Method::Get => r#"{"access_token":"t","token_type":"Bearer"}"#.to_string(),
        };
        Ok(Response {
            status: 200,
            body: body.into_bytes(),
        })
    }
}

impl Https for Stub {
    fn get(&self, url: &str, _: &[(&str, &str)], _: u64) -> Result<Response, HttpsError> {
        let payload = if url.contains("/secrets/env/") {
            ENV_PAYLOAD
        } else {
            FILE_PAYLOAD
        };
        let body = format!(r#"{{"payload":{{"data":"{}"}}}}"#, STANDARD.encode(payload));
        Ok(Response {
            status: 200,
            body: body.into_bytes(),
        })
    }
}

/// S3 with one object, `app/app.conf`; any other key is not there.
impl Download for Stub {
    fn download(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        out: &mut dyn Write,
        _: u64,
    ) -> Result<Response, DownloadError> {
        assert!(headers.iter().any(|(name, value)| *name == "authorization"
            && value.contains(&format!("Credential={S3_KEY_ID}/"))));
        if url != "https://objectstorage.r.origincloud.zone/b/app/app.conf" {
            let body = b"<Error><Code>NoSuchKey</Code></Error>".to_vec();
            return Ok(Response { status: 404, body });
        }
        out.write_all(OBJECT).map_err(DownloadError::Write)?;
        Ok(Response {
            status: 200,
            body: Vec::new(),
        })
    }
}

fn stub_sources() -> Sources {
    Sources {
        secrets: SecretFetcher::new(Box::new(Stub), Arc::new(Stub)),
        objects: ObjectFetcher::new(Box::new(Stub), Arc::new(Stub)),
    }
}

fn object(key: &str) -> FileSource {
    let bucket = "//objectstorage.origincloudapis.eu/projects/p/regions/r/buckets/b";
    FileSource::Object(ObjectRef::new(bucket, key).unwrap())
}

fn secret(name: &str) -> SecretRef {
    SecretRef::new(format!(
        "//secretmanager.origincloudapis.eu/projects/p/regions/r/secrets/{name}/versions/latest"
    ))
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The files below `dir` that hold `needle`.
fn files_with(dir: &Path, needle: &[u8], found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            files_with(&entry.path(), needle, found);
        } else if kind.is_file()
            && fs::read(entry.path())
                .unwrap()
                .windows(needle.len())
                .any(|window| window == needle)
        {
            found.push(entry.path());
        }
    }
}

/// There is one container, so one test runs it at a time.
static CONTAINER: Mutex<()> = Mutex::new(());

const REGISTRY: &str = "public.ecr.aws";
const REPOSITORY: &str = "docker/library/busybox";
const TAG: &str = "1.36";
/// How long a test waits for something before it fails.
const PATIENCE: Duration = Duration::from_secs(120);
const MANY_LAYERS_DIGEST: &str =
    "sha256:00bc86618629af00d2937fdc5a5d63db3ff8450acf52f0636ec813c7f4902929";

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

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

/// [`ensure_image`] retries for as long as it takes, so it has a thread of its
/// own, which a test that gave up waiting leaves behind.
fn pull(image: &ImageRef, state: &Path, console: &Console) -> PinnedImage {
    let (sender, pulled) = channel();
    let (wanted, state, into) = (image.clone(), state.to_path_buf(), console.clone());
    std::thread::spawn(move || {
        let mut puller = ContainerdPuller::new(socket()).expect("a runtime");
        let _ = sender.send(ensure_image(
            &wanted,
            &mut puller,
            &BlockCredentials {
                fetcher: &stub_sources().secrets,
                reference: None,
            },
            &DigestRecord::new(state),
            &SystemClock::new(),
            &into,
        ));
    });
    pulled
        .recv_timeout(PATIENCE)
        .unwrap_or_else(|_| panic!("no image {image:?}: {}", said_by(console, &mut Vec::new())))
}

struct Run {
    code: u32,
    journal: Vec<String>,
    console: String,
}

/// Runs `config` and collects what reached journald (a socket of the test's
/// own) and the console.
fn run(config: &ContainerConfig, image: &PinnedImage, paths: &RunPaths, dir: &Path) -> Run {
    try_run(config, image, paths, dir).expect("the container runs")
}

fn try_run(
    config: &ContainerConfig,
    image: &PinnedImage,
    paths: &RunPaths,
    dir: &Path,
) -> Result<Run, RunError> {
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

    let code = run_container(
        config,
        image,
        paths,
        sink,
        &console,
        &Shutdown::new(),
        &Arc::new(stub_sources()),
    )?;

    let mut journal = Vec::new();
    let mut buffer = vec![0u8; 64 * 1024];
    while let Ok(n) = server.recv(&mut buffer) {
        journal.push(String::from_utf8_lossy(&buffer[..n]).into_owned());
    }
    let mut written = Vec::new();
    console.drain_into(&mut written).unwrap();
    Ok(Run {
        code,
        journal,
        console: String::from_utf8(written).unwrap(),
    })
}

fn paths(dir: &Path) -> RunPaths {
    RunPaths {
        socket: socket().into(),
        files: dir.join("files"),
        io: dir.join("io"),
        probe: dir.join("probe"),
        volumes: dir.join("volumes"),
        launcher: env!("CARGO_BIN_EXE_origin-container-supervisor").into(),
        ..RunPaths::default()
    }
}

#[test]
#[ignore = "needs root, containerd and a registry"]
fn runs_the_container_by_tag_and_by_digest() {
    let _one = CONTAINER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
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

#[test]
#[ignore = "needs root, containerd, a registry and a static build"]
fn runs_the_container_with_secrets_that_never_reach_the_disk() {
    let _one = CONTAINER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let paths = paths(dir.path());
    let image = pull(
        &image_ref(Some(TAG), None),
        &dir.path().join("state"),
        &Console::new(1 << 20),
    );

    // Found on PATH by the launcher. The values are compared by their hash,
    // as an expected value in the arguments would be in the spec.
    let mut config = container(image_ref(Some(TAG), None));
    config.command = Some(vec!["sh".into(), "-c".into()]);
    config.args = Some(vec![
        [
            "echo \"pid=$$\"",
            "echo \"env=$(printf %s \"$SECRET_VALUE\" | sha256sum | cut -d' ' -f1)\"",
            "echo \"plain=$PLAIN\"",
            "echo \"file=$(sha256sum /etc/origin/key | cut -d' ' -f1)\"",
            "echo \"stat=$(stat -c '%a %u %g' /etc/origin/key)\"",
            "(echo more >> /etc/origin/key) 2>&1 | sed 's/^/write: /'",
            "exit 5",
        ]
        .join("\n"),
    ]);
    config
        .env
        .insert("SECRET_VALUE".to_string(), EnvValue::Secret(secret("env")));
    // Shows that the search below finds what is saved with the spec.
    let marker = "origin-plain-marker-31c8";
    config
        .env
        .insert("PLAIN".to_string(), EnvValue::Plain(marker.to_string()));
    config.files = vec![File {
        path: "/etc/origin/key".to_string(),
        mode: 0o600,
        source: FileSource::Secret(secret("file")),
    }];

    for (user, owner) in [(None, "0 0"), (Some((1000, 1001)), "1000 1001")] {
        config.user = user.map(|(uid, gid)| User {
            uid,
            gid: Some(gid),
        });
        let run = run(&config, &image, &paths, dir.path());
        assert_eq!(run.code, 5, "{}", run.console);
        let journal = run.journal.join("");
        for expected in [
            "MESSAGE=pid=1\n".to_string(),
            format!("MESSAGE=env={}\n", sha256(ENV_PAYLOAD)),
            format!("MESSAGE=plain={marker}\n"),
            format!("MESSAGE=file={}\n", sha256(FILE_PAYLOAD)),
            format!("MESSAGE=stat=600 {owner}\n"),
        ] {
            assert!(journal.contains(&expected), "{expected:?} not in {journal}");
        }
        // The owner may write by its mode: only the mount refuses.
        assert!(journal.contains("Read-only file system"), "{journal}");
        for text in [&journal, &run.console] {
            assert!(!text.contains("origin-secret-"), "{text}");
        }
    }

    // The container and its spec are still in containerd's database.
    let root: PathBuf = std::env::var("ORIGIN_TEST_CONTAINERD_ROOT")
        .unwrap_or_else(|_| "/var/lib/containerd".to_string())
        .into();
    let mut found = Vec::new();
    files_with(&root, marker.as_bytes(), &mut found);
    assert!(!found.is_empty(), "the search does not see the spec");
    for payload in [&b"origin-secret-env-5d1e"[..], b"origin-secret-file-9b42"] {
        let mut found = Vec::new();
        files_with(&root, payload, &mut found);
        assert!(found.is_empty(), "a payload is on disk: {found:?}");
    }

    // A command that is not there fails the start, as without the launcher.
    config.command = Some(vec!["no-such-command".into()]);
    config.args = None;
    let error = match try_run(&config, &image, &paths, dir.path()) {
        Ok(run) => panic!("it ran: {}", run.console),
        Err(error) => error.to_string(),
    };
    assert!(
        error.contains("cannot execute \"no-such-command\""),
        "{error}"
    );
}

#[test]
#[ignore = "needs root, containerd and a registry"]
fn runs_the_container_with_an_object_file() {
    let _one = CONTAINER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let paths = paths(dir.path());
    let image = pull(
        &image_ref(Some(TAG), None),
        &dir.path().join("state"),
        &Console::new(1 << 20),
    );

    let mut config = container(image_ref(Some(TAG), None));
    config.command = Some(vec!["/bin/sh".into(), "-c".into()]);
    config.args = Some(vec![
        [
            "echo \"file=$(sha256sum /etc/app/app.conf | cut -d' ' -f1)\"",
            "echo \"stat=$(stat -c '%a %u %g' /etc/app/app.conf)\"",
            "(echo more >> /etc/app/app.conf) 2>&1 | sed 's/^/write: /'",
        ]
        .join("\n"),
    ]);
    // An inline file next to it, on the same tmpfs.
    config.files = vec![
        File {
            path: "/etc/app/app.conf".to_string(),
            mode: 0o640,
            source: object("app/app.conf"),
        },
        File {
            path: "/etc/app/other".to_string(),
            mode: 0o444,
            source: FileSource::Content("inline".to_string()),
        },
    ];
    config.user = Some(User {
        uid: 1000,
        gid: Some(1001),
    });

    // Twice: each start fetches onto a tmpfs of its own.
    for _ in 0..2 {
        let run = run(&config, &image, &paths, dir.path());
        assert_eq!(run.code, 0, "{}", run.console);
        let journal = run.journal.join("");
        for expected in [
            format!("MESSAGE=file={}\n", sha256(OBJECT)),
            "MESSAGE=stat=640 1000 1001\n".to_string(),
        ] {
            assert!(journal.contains(&expected), "{expected:?} not in {journal}");
        }
        assert!(journal.contains("Read-only file system"), "{journal}");
        for text in [&journal, &run.console] {
            for secret in ["origin-object-content-", "origin-s3-"] {
                assert!(!text.contains(secret), "{text}");
            }
        }
    }

    let root: PathBuf = std::env::var("ORIGIN_TEST_CONTAINERD_ROOT")
        .unwrap_or_else(|_| "/var/lib/containerd".to_string())
        .into();
    for needle in [&b"origin-object-content-"[..], b"origin-s3-"] {
        let mut found = Vec::new();
        files_with(&root, needle, &mut found);
        assert!(found.is_empty(), "on disk: {found:?}");
    }

    // An object that is not there fails the start, before the container.
    config.files[0].source = object("app/missing");
    let error = match try_run(&config, &image, &paths, dir.path()) {
        Ok(run) => panic!("it ran: {}", run.console),
        Err(error) => error.to_string(),
    };
    assert_eq!(
        error,
        "files[0].object: cannot fetch the object: S3 answers 404 NoSuchKey"
    );
}

/// An image of many layers, pinned by digest: PostgreSQL's, whose user is made
/// in a layer above the base system's.
#[test]
#[ignore = "needs root, containerd and a registry"]
fn runs_an_image_of_many_layers() {
    let _one = CONTAINER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let paths = paths(dir.path());
    let image_ref = ImageRef {
        registry: REGISTRY.to_string(),
        repository: "docker/library/postgres".to_string(),
        tag: None,
        digest: Some(MANY_LAYERS_DIGEST.to_string()),
    };
    let image = pull(
        &image_ref,
        &dir.path().join("state"),
        &Console::new(1 << 20),
    );
    let layers = runtime().block_on(async {
        let containerd = Containerd::connect(&paths.socket).await.unwrap();
        let settings = containerd.image_settings(&image.pinned.to_string()).await;
        settings.unwrap().diff_ids.len()
    });
    assert!(layers >= 12, "the image has only {layers} layers");

    let mut config = container(image_ref);
    config.command = Some(vec!["/bin/sh".into(), "-c".into()]);
    config.args = Some(vec!["echo \"user=$(id -un) home=$HOME\"".to_string()]);
    config.user = Some(User {
        uid: 999,
        gid: None,
    });
    let run = run(&config, &image, &paths, dir.path());
    assert_eq!(run.code, 0, "{}", run.console);
    let journal = run.journal.join("");
    assert!(
        journal.contains("MESSAGE=user=postgres home=/var/lib/postgresql\n"),
        "{journal}"
    );
}

/// With this many layers the probe's options do not fit in a page, whatever
/// image a registry has.
#[test]
#[ignore = "needs root and containerd"]
fn reads_the_users_through_more_layers_than_fit_in_a_page() {
    let _one = CONTAINER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let runtime = runtime();
    let layered = runtime.block_on(layers::layered(&socket(), 64));
    let options: usize = layered.mounts[0].options.iter().map(String::len).sum();
    assert!(options > 4096, "only {options} bytes of options");

    let users = host::read_user_database(&layered.mounts, &dir.path().join("probe"));

    runtime.block_on(layered.remove(&socket()));
    let (passwd, group) = users.unwrap();
    assert_eq!(passwd.as_deref(), Some("bottom\n"));
    assert_eq!(group.as_deref(), Some("top\n"));
}

/// A start's snapshot has no container yet when it is prepared, and the
/// deletions before it (the earlier start's, the pull's lease) have containerd
/// collect garbage at any moment.
#[test]
#[ignore = "needs containerd"]
fn keeps_a_prepared_snapshot_through_a_garbage_collection() {
    // The others search containerd's root, which this changes.
    let _one = CONTAINER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    runtime().block_on(async {
        let containerd = Containerd::connect(Path::new(&socket())).await.unwrap();
        // Not the container's id, and on no image: none is needed.
        let key = format!("origin-gc-test-{}", std::process::id());
        containerd.prepare_snapshot(&key, "").await.unwrap();

        garbage::collect(&socket()).await;

        garbage::assert_snapshot(&socket(), &key).await;
        containerd.remove_previous(&key).await.unwrap();
    });
}

/// Secret Manager with a Docker config for `host`, a new one at each access:
/// the passwords in order, the last one from then on.
struct DockerConfigs {
    host: String,
    passwords: Mutex<Vec<&'static str>>,
}

impl Https for DockerConfigs {
    fn get(&self, _: &str, _: &[(&str, &str)], _: u64) -> Result<Response, HttpsError> {
        let mut passwords = self.passwords.lock().unwrap();
        let password = if passwords.len() > 1 {
            passwords.remove(0)
        } else {
            passwords[0]
        };
        let auth = STANDARD.encode(format!("{USER}:{password}"));
        let config = format!(r#"{{"auths":{{"{}":{{"auth":"{auth}"}}}}}}"#, self.host);
        let body = format!(r#"{{"payload":{{"data":"{}"}}}}"#, STANDARD.encode(config));
        Ok(Response {
            status: 200,
            body: body.into_bytes(),
        })
    }
}

fn private_image(registry: &Registry, repository: &str) -> ImageRef {
    ImageRef {
        registry: registry.host.clone(),
        repository: repository.to_string(),
        tag: Some("v1".to_string()),
        digest: None,
    }
}

fn pull_private(
    registry: &Registry,
    repository: &str,
    credential: Option<&Credential>,
) -> Result<String, String> {
    let reference = Reference {
        registry: registry.host.clone(),
        repository: repository.to_string(),
        selector: Selector::Tag("v1".to_string()),
    };
    ContainerdPuller::new(socket())
        .expect("a runtime")
        .pull(&reference, credential)
        .map_err(|error| error.to_string())
}

fn assert_no_credentials(text: &str) {
    let basic = STANDARD.encode(format!("{USER}:{PASSWORD}"));
    assert!(!text.contains(PASSWORD) && !text.contains(&basic), "{text}");
}

#[test]
#[ignore = "needs root, containerd and a certificate it trusts"]
fn pulls_from_a_private_registry_without_keeping_the_credentials() {
    // Not while another test changes what is below containerd's root.
    let _one = CONTAINER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let right = Credential::new(USER, PASSWORD);
    let wrong = Credential::new(USER, "not-the-password");
    // Images containerd does not have from an earlier run, so that it fetches
    // their blobs.
    let unique = std::process::id();

    for (login, name) in [(Login::Basic, "basic"), (Login::TokenServer, "token")] {
        let registry = Registry::start(login, BlobStore::Open);
        let repository = format!("team/{name}-{unique}");
        for credential in [None, Some(&wrong)] {
            let error = pull_private(&registry, &repository, credential)
                .expect_err("the registry requires a login");
            assert!(error.contains("containerd could not pull"), "{error}");
            assert_no_credentials(&error);
        }
        assert_eq!(
            pull_private(&registry, &repository, Some(&right)).unwrap(),
            registry.digest(&repository),
            "{name}"
        );
        // The blobs came from the other host, which was sent nothing.
        let blobs = registry.blob_requests.lock().unwrap();
        assert!(!blobs.is_empty(), "{name}: no redirect was followed");
        assert!(
            blobs.iter().all(|seen| seen.authorization.is_none()),
            "{blobs:?}"
        );
    }

    // Nor when that host asks: containerd then asks for its credentials.
    let registry = Registry::start(Login::Basic, BlobStore::AsksForLogin);
    let error = pull_private(&registry, &format!("team/asked-{unique}"), Some(&right))
        .expect_err("the blob store gives nothing");
    assert_no_credentials(&error);
    let blobs = registry.blob_requests.lock().unwrap().clone();
    assert!(!blobs.is_empty(), "no redirect was followed: {error}");
    assert!(
        blobs.iter().all(|seen| seen.authorization.is_none()),
        "{blobs:?}"
    );

    // As the supervisor does it: the tag is pinned, and a secret that is
    // corrected takes effect at the next retry.
    let registry = Registry::start(Login::Basic, BlobStore::Open);
    let secrets = DockerConfigs {
        host: registry.host.clone(),
        passwords: Mutex::new(vec!["not-the-password", PASSWORD]),
    };
    let fetcher = SecretFetcher::new(Box::new(Stub), Arc::new(secrets));
    let reference = secret("registry");
    let credentials = BlockCredentials {
        fetcher: &fetcher,
        reference: Some(&reference),
    };
    let console = Console::new(1 << 20);
    let supervised = format!("team/supervised-{unique}");
    let pinned = ensure_image(
        &private_image(&registry, &supervised),
        &mut ContainerdPuller::new(socket()).expect("a runtime"),
        &credentials,
        &DigestRecord::new(dir.path().join("state")),
        &SystemClock::new(),
        &console,
    );
    assert_eq!(
        pinned.pinned.digest(),
        Some(registry.digest(&supervised).as_str())
    );
    let mut written = Vec::new();
    console.drain_into(&mut written).unwrap();
    let written = String::from_utf8(written).unwrap();
    assert!(written.contains("trying again"), "{written}");
    assert_no_credentials(&written);
    assert!(matches!(
        credentials.lookup(&registry.host),
        Ok(Lookup::Found(_))
    ));

    // Neither the password nor its basic form is below containerd's root,
    // where the images' names are.
    let root: PathBuf = std::env::var("ORIGIN_TEST_CONTAINERD_ROOT")
        .unwrap_or_else(|_| "/var/lib/containerd".to_string())
        .into();
    let mut found = Vec::new();
    files_with(&root, supervised.as_bytes(), &mut found);
    assert!(!found.is_empty(), "the search does not see the image");
    let basic = STANDARD.encode(format!("{USER}:{PASSWORD}"));
    for needle in [PASSWORD, &basic] {
        let mut found = Vec::new();
        files_with(&root, needle.as_bytes(), &mut found);
        assert!(found.is_empty(), "the credentials are on disk: {found:?}");
    }
}

/// Everything the containers log, read as it arrives: a socket nobody reads
/// would hold them up.
fn collect_journal(socket: &Path) -> Arc<Mutex<Vec<String>>> {
    let server = UnixDatagram::bind(socket).unwrap();
    let entries = Arc::new(Mutex::new(Vec::new()));
    let into = entries.clone();
    std::thread::spawn(move || {
        let mut buffer = vec![0u8; 64 * 1024];
        while let Ok(n) = server.recv(&mut buffer) {
            let entry = String::from_utf8_lossy(&buffer[..n]).into_owned();
            into.lock().unwrap().push(entry);
        }
    });
    entries
}

/// Ends what a panicking test leaves running. A `thread::scope` joins its
/// threads before the panic goes on, and they run until they are told to stop,
/// so this is declared inside the scope. Left running, the containers would
/// also be in the next test's way.
struct StopOnPanic<'a> {
    shutdown: &'a Shutdown,
    sidecars: &'a Sidecars<Platform>,
    /// The main container's socket, in a test that runs one.
    main: Option<&'a Path>,
    console: &'a Console,
}

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        self.shutdown.request();
        if let Some(socket) = self.main {
            stop_container(socket, &SystemClock::new(), self.console);
        }
        self.sidecars.stop();
    }
}

/// Waits until `text` is in what `read` adds up to.
fn wait_for(text: &str, mut read: impl FnMut() -> String) {
    let started = std::time::Instant::now();
    loop {
        let all = read();
        if all.contains(text) {
            return;
        }
        assert!(started.elapsed() < PATIENCE, "{text:?} not in {all}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A sidecar that runs `script` in a shell.
fn sidecar(name: &str, tag: &str, script: &str) -> Sidecar {
    let mut config = container(image_ref(Some(tag), None));
    config.command = Some(vec!["/bin/sh".into(), "-c".into()]);
    config.args = Some(vec![script.to_string()]);
    config.restart_policy = RestartPolicy::Always;
    Sidecar {
        name: name.to_string(),
        container: config,
    }
}

fn sidecars(
    list: Vec<Sidecar>,
    dir: &Path,
    journal_socket: &Path,
    console: &Console,
) -> Sidecars<Platform> {
    let names = list.iter().map(|sidecar| sidecar.name.clone()).collect();
    let platform = Platform {
        sidecars: list,
        paths: paths(dir),
        state_dir: dir.join("state"),
        journal_socket: journal_socket.to_path_buf(),
        sources: Arc::new(stub_sources()),
    };
    Sidecars::new(platform, names, GRACE, console.clone())
}

/// What the console has said so far, added to `said`.
fn said_by(console: &Console, said: &mut Vec<u8>) -> String {
    console.drain_into(said).unwrap();
    String::from_utf8_lossy(said).into_owned()
}

#[test]
#[ignore = "needs root, containerd and a registry"]
fn runs_sidecars_beside_the_main_container() {
    let _one = CONTAINER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let paths = paths(dir.path());
    let socket = dir.path().join("journal");
    let entries = collect_journal(&socket);
    let journal = || entries.lock().unwrap().join("");
    let console = Console::new(1 << 20);
    let mut said = Vec::new();

    // A server on loopback, and as PID 1 it has to handle `SIGTERM` itself.
    let mut server = sidecar(
        "server",
        "no-such-tag",
        "mkdir /tmp/www && cp /etc/answer /tmp/www/answer \
         && httpd -p 127.0.0.1:18099 -h /tmp/www \
         && trap 'echo server-stops; exit 0' TERM; while :; do sleep 0.1; done",
    );
    server.container.files = vec![File {
        path: "/etc/answer".to_string(),
        mode: 0o444,
        source: FileSource::Content("from-the-sidecar\n".to_string()),
    }];
    let crashing = sidecar("crashing", TAG, "echo crashing-runs; exit 3");
    let sidecars = sidecars(vec![server, crashing], dir.path(), &socket, &console);

    let image = pull(
        &image_ref(Some(TAG), None),
        &dir.path().join("state"),
        &Console::new(1 << 20),
    );
    let mut config = container(image_ref(Some(TAG), None));
    config.command = Some(vec!["/bin/sh".into(), "-c".into()]);
    config.args = Some(vec![
        "trap 'wget -qO- http://127.0.0.1:18099/answer; exit 0' TERM; echo main-runs; \
         while :; do sleep 0.1; done"
            .to_string(),
    ]);

    let shutdown = Shutdown::new();
    let sink = Arc::new(JournalAndConsole::new(
        Journal::new(&socket, "origin-container").unwrap(),
        console.clone(),
    ));
    std::thread::scope(|scope| {
        let _stop = StopOnPanic {
            shutdown: &shutdown,
            sidecars: &sidecars,
            main: Some(&paths.socket),
            console: &console,
        };
        let starting = scope.spawn(|| sidecars.start(&shutdown));
        let waiting = std::time::Instant::now();
        while !starting.is_finished() {
            assert!(
                waiting.elapsed() < PATIENCE,
                "the sidecars have not started: {}",
                said_by(&console, &mut said)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(starting.join().unwrap());
        let main = scope.spawn(|| {
            run_container(
                &config,
                &image,
                &paths,
                sink,
                &console,
                &shutdown,
                &Arc::new(stub_sources()),
            )
        });
        wait_for("MESSAGE=main-runs\n", journal);
        wait_for("sidecar crashing: restart policy ALWAYS: restart 2", || {
            said_by(&console, &mut said)
        });
        stop_container(&paths.socket, &SystemClock::new(), &console);
        assert_eq!(main.join().unwrap().expect("the container runs"), 0);
    });
    sidecars.stop();

    // The main container reached its sidecar while it was stopping.
    wait_for(
        "MESSAGE=from-the-sidecar\nPRIORITY=6\nSYSLOG_IDENTIFIER=origin-container\n\
         CONTAINER_STREAM=stdout\nCONTAINER_NAME=main\n",
        journal,
    );
    wait_for(
        "MESSAGE=server-stops\nPRIORITY=6\nSYSLOG_IDENTIFIER=origin-container\n\
         CONTAINER_STREAM=stdout\nCONTAINER_NAME=server\n",
        journal,
    );
    let said = said_by(&console, &mut said);
    let at = |text: &str| {
        said.find(text)
            .unwrap_or_else(|| panic!("{text:?} not in {said}"))
    };
    assert!(
        at("sidecar server: starting the container")
            < at("sidecar crashing: starting the container")
    );
    assert!(
        at("sidecar crashing: starting the container") < at("supervisor: starting the container")
    );
    assert!(at("the container has stopped") < at("stopping the sidecars"));
    at("crashing/stdout: crashing-runs");
    assert!(!said.contains("sending SIGKILL"), "{said}");
}

#[test]
#[ignore = "needs root, containerd and a registry"]
fn a_sidecar_whose_image_cannot_be_pulled_holds_back_what_comes_after() {
    let _one = CONTAINER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("journal");
    let _entries = collect_journal(&socket);
    let console = Console::new(1 << 20);
    let mut said = Vec::new();
    let waits = "trap 'exit 0' TERM; while :; do sleep 0.1; done";
    let sidecars = sidecars(
        vec![
            sidecar("first", "no-such-tag", waits),
            sidecar("second", "no-such-tag", waits),
        ],
        dir.path(),
        &socket,
        &console,
    );

    let shutdown = Shutdown::new();
    std::thread::scope(|scope| {
        let _stop = StopOnPanic {
            shutdown: &shutdown,
            sidecars: &sidecars,
            main: None,
            console: &console,
        };
        let starting = scope.spawn(|| sidecars.start(&shutdown));
        wait_for("sidecar second: pull of image", || {
            said_by(&console, &mut said)
        });
        assert!(!starting.is_finished());
        shutdown.request();
        assert!(!starting.join().unwrap());
    });
    sidecars.stop();
    let said = said_by(&console, &mut said);
    assert!(
        said.contains("sidecar first: the container is stopped"),
        "{said}"
    );
}
