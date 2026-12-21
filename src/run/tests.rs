//! What a start does about secrets before it reaches containerd.

use std::io;
use std::sync::Mutex;
use std::time::Instant;

use super::*;
use crate::config::model::{EnvValue, ImageRef, RestartPolicy, SecretRef};
use crate::https::{Https, HttpsError};
use crate::image::reference::Reference;
use crate::metadata::http::{Method, Request, Response, Transport};

struct Metadata;

impl Transport for Metadata {
    fn send(&self, request: &Request) -> io::Result<Response> {
        let body: &[u8] = match request.method {
            Method::Put => b"session",
            Method::Get => br#"{"access_token":"t0k3n-do-not-print"}"#,
        };
        Ok(Response {
            status: 200,
            body: body.to_vec(),
        })
    }
}

/// Answers with `body`, or after a long time when there is none.
struct Api(Option<(u16, &'static str)>);

impl Https for Api {
    fn get(&self, _: &str, _: &[(&str, &str)], _: u64) -> Result<Response, HttpsError> {
        let Some((status, body)) = self.0 else {
            thread::sleep(Duration::from_secs(60));
            return Err(HttpsError::new("timeout"));
        };
        Ok(Response {
            status,
            body: body.as_bytes().to_vec(),
        })
    }
}

#[derive(Default)]
struct Lines(Mutex<Vec<u8>>);

impl LineSink for Lines {
    fn line(&self, _: Stream, text: &[u8]) {
        self.0.lock().unwrap().extend_from_slice(text);
    }
}

fn config() -> ContainerConfig {
    let reference = "//secretmanager.origincloudapis.eu/projects/p/regions/r/secrets/s/versions/1";
    ContainerConfig {
        image: ImageRef {
            registry: "docker.io".into(),
            repository: "library/busybox".into(),
            tag: None,
            digest: None,
        },
        command: None,
        args: None,
        env: [(
            "DB_PASSWORD".to_string(),
            EnvValue::Secret(SecretRef::new(reference)),
        )]
        .into(),
        files: vec![],
        volume_mounts: vec![],
        working_dir: None,
        user: None,
        restart_policy: RestartPolicy::Always,
        registry_credentials: None,
    }
}

/// One start with no containerd to reach: answers its error and what the
/// console and the journal got.
fn start(api: Api, shutdown: &Shutdown) -> (String, String) {
    let requested = Reference::from_image_ref(&config().image);
    let pinned = requested.pinned(&format!("sha256:{}", "0".repeat(64)));
    let image = PinnedImage { requested, pinned };
    let paths = RunPaths {
        socket: "/nonexistent/containerd.sock".into(),
        ..RunPaths::default()
    };
    let console = Console::new(4096);
    let lines = Arc::new(Lines::default());
    let sources = Arc::new(Sources {
        secrets: SecretFetcher::new(Box::new(Metadata), Arc::new(api)),
        objects: ObjectFetcher::platform(),
    });
    let error = run_container(
        &config(),
        &image,
        &paths,
        lines.clone(),
        &console,
        shutdown,
        &sources,
    )
    .unwrap_err();
    let mut written = Vec::new();
    console.drain_into(&mut written).unwrap();
    written.extend_from_slice(&lines.0.lock().unwrap());
    (error.to_string(), String::from_utf8(written).unwrap())
}

#[test]
fn a_secret_that_cannot_be_fetched_stops_the_start_before_containerd() {
    let body = r#"{"error":{"status":"NOT_FOUND","message":"no such version"}}"#;
    let (error, said) = start(Api(Some((404, body))), &Shutdown::new());
    assert_eq!(
        error,
        "env.DB_PASSWORD: cannot fetch the secret: Secret Manager answers 404 NOT_FOUND: \
         no such version"
    );
    assert_eq!(said, "");
}

#[test]
fn a_fetched_secret_is_not_said_on_the_way_to_containerd() {
    // "c2VjcmV0LXBheWxvYWQ=" is "secret-payload".
    let body = r#"{"payload":{"data":"c2VjcmV0LXBheWxvYWQ="}}"#;
    let (error, said) = start(Api(Some((200, body))), &Shutdown::new());
    assert!(error.contains("cannot reach containerd"), "{error}");
    for text in [error, said] {
        assert!(!text.contains("secret-payload"), "{text}");
        assert!(!text.contains("t0k3n"), "{text}");
    }
}

#[test]
fn a_shutdown_does_not_wait_for_a_fetch() {
    let shutdown = Arc::new(Shutdown::new());
    let requester = shutdown.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        requester.request();
    });
    let started = Instant::now();
    let (error, _) = start(Api(None), &shutdown);
    assert!(error.contains("shutting down"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(10));
}
