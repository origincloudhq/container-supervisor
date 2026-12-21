//! A registry that requires a login, over TLS on the loopback, for containerd
//! to pull from: just enough of the distribution API for one tiny image per
//! repository.
//!
//! Blobs are redirected to a blob store on another host (`localhost`, the
//! registry being `127.0.0.1`), which records what it is sent.
//!
//! containerd must trust the certificate, so it comes from outside:
//! `ORIGIN_TEST_REGISTRY_CERT` and `ORIGIN_TEST_REGISTRY_KEY` name PEM files
//! of a certificate for `127.0.0.1` and `localhost` that is among the CA
//! certificates of the OS containerd runs on.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use sha2::{Digest, Sha256};

pub const USER: &str = "alice";
pub const PASSWORD: &str = "origin-registry-password-7f3a";
const TOKEN: &str = "registry-token";

/// How the registry asks who is there.
#[derive(Clone, Copy)]
pub enum Login {
    /// Basic authentication on every request.
    Basic,
    /// A token from the registry's token server, which wants the password.
    TokenServer,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BlobStore {
    Open,
    /// Answers every request with a challenge for basic authentication.
    AsksForLogin,
}

/// One request a server got.
#[derive(Clone, Debug)]
pub struct Seen {
    /// Read through `Debug`, in a failing assertion.
    #[allow(dead_code)]
    pub path: String,
    pub authorization: Option<String>,
}

pub struct Registry {
    /// `127.0.0.1:<port>`.
    pub host: String,
    pub blob_requests: Arc<Mutex<Vec<Seen>>>,
}

struct Request {
    method: String,
    path: String,
    authorization: Option<String>,
}

struct Answer {
    status: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

fn answer(status: &'static str, body: impl Into<Vec<u8>>) -> Answer {
    Answer {
        status,
        headers: Vec::new(),
        body: body.into(),
    }
}

impl Answer {
    fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

pub fn digest_of(bytes: &[u8]) -> String {
    let hex: String = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("sha256:{hex}")
}

/// An empty tar archive.
fn layer() -> Vec<u8> {
    vec![0; 1024]
}

/// The image of `repository`: its config differs from every other's, so that
/// containerd has to fetch it.
fn image_config(repository: &str) -> Vec<u8> {
    format!(
        r#"{{"architecture":"amd64","os":"linux","config":{{"Labels":{{"repository":"{repository}"}}}},"rootfs":{{"type":"layers","diff_ids":["{}"]}}}}"#,
        digest_of(&layer())
    )
    .into_bytes()
}

fn manifest(repository: &str) -> Vec<u8> {
    let config = image_config(repository);
    format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{}","size":{}}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar","digest":"{}","size":{}}}]}}"#,
        digest_of(&config),
        config.len(),
        digest_of(&layer()),
        layer().len()
    )
    .into_bytes()
}

fn tls() -> Arc<ServerConfig> {
    let path = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let certificate = CertificateDer::from_pem_file(path("ORIGIN_TEST_REGISTRY_CERT")).unwrap();
    let key = PrivateKeyDer::from_pem_file(path("ORIGIN_TEST_REGISTRY_KEY")).unwrap();
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(
        ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .unwrap(),
    )
}

/// Serves `respond` on a port of the loopback until the process ends.
fn listen(respond: impl Fn(&Request) -> Answer + Send + Sync + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = tls();
    let respond = Arc::new(respond);
    thread::spawn(move || {
        for tcp in listener.incoming().flatten() {
            let (config, respond) = (config.clone(), respond.clone());
            thread::spawn(move || serve(tcp, config, respond.as_ref()));
        }
    });
    port
}

/// One request and its answer; the connection is closed after it.
fn serve(tcp: TcpStream, config: Arc<ServerConfig>, respond: &dyn Fn(&Request) -> Answer) {
    let mut tls = StreamOwned::new(ServerConnection::new(config).unwrap(), tcp);
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match tls.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let header = |wanted: &str| {
        head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case(wanted)
                .then(|| value.trim().to_string())
        })
    };
    let mut body = vec![0; header("content-length").map_or(0, |n| n.parse().unwrap_or(0))];
    if tls.read_exact(&mut body).is_err() {
        return;
    }
    let mut first = head.split_whitespace();
    let request = Request {
        method: first.next().unwrap_or_default().to_string(),
        path: first.next().unwrap_or_default().to_string(),
        authorization: header("authorization"),
    };
    let answer = respond(&request);
    let mut out = format!(
        "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        answer.status,
        answer.body.len()
    );
    for (name, value) in &answer.headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("\r\n");
    let mut out = out.into_bytes();
    if request.method != "HEAD" {
        out.extend_from_slice(&answer.body);
    }
    let _ = tls.write_all(&out);
    tls.conn.send_close_notify();
    let _ = tls.flush();
}

impl Registry {
    pub fn start(login: Login, blob_store: BlobStore) -> Registry {
        let blob_requests = Arc::new(Mutex::new(Vec::new()));
        let seen = blob_requests.clone();
        let blob_port = listen(move |request| {
            seen.lock().unwrap().push(Seen {
                path: request.path.clone(),
                authorization: request.authorization.clone(),
            });
            if blob_store == BlobStore::AsksForLogin {
                return answer("401 Unauthorized", "")
                    .header("WWW-Authenticate", r#"Basic realm="blobs""#);
            }
            // `/<repository>/<digest>`.
            let (repository, digest) = request.path[1..].rsplit_once('/').expect("a blob's path");
            let blob = [image_config(repository), layer()]
                .into_iter()
                .find(|blob| digest_of(blob) == digest);
            match blob {
                Some(blob) => answer("200 OK", blob),
                None => answer("404 Not Found", ""),
            }
        });

        let listener_port = Arc::new(Mutex::new(0));
        let own_port = listener_port.clone();
        let basic = format!("Basic {}", STANDARD.encode(format!("{USER}:{PASSWORD}")));
        let port = listen(move |request| {
            let path = request.path.split('?').next().unwrap_or_default();
            let authorization = request.authorization.as_deref();
            if path == "/token" {
                return match request.method.as_str() {
                    // No OAuth: the client then asks with a GET.
                    "POST" => answer("404 Not Found", ""),
                    _ if authorization == Some(basic.as_str()) => answer(
                        "200 OK",
                        format!(r#"{{"token":"{TOKEN}","access_token":"{TOKEN}"}}"#),
                    ),
                    _ => answer("401 Unauthorized", ""),
                };
            }
            let Some(rest) = path.strip_prefix("/v2/") else {
                return answer("404 Not Found", "");
            };
            let (repository, kind, reference) = match rest.split_once("/manifests/") {
                Some((repository, reference)) => (repository, "manifests", reference),
                None => match rest.split_once("/blobs/") {
                    Some((repository, digest)) => (repository, "blobs", digest),
                    None => return answer("404 Not Found", ""),
                },
            };
            let (wanted, challenge) = match login {
                Login::Basic => (basic.clone(), r#"Basic realm="test""#.to_string()),
                Login::TokenServer => (
                    format!("Bearer {TOKEN}"),
                    format!(
                        r#"Bearer realm="https://127.0.0.1:{}/token",service="test",scope="repository:{repository}:pull""#,
                        own_port.lock().unwrap()
                    ),
                ),
            };
            if authorization != Some(wanted.as_str()) {
                return answer("401 Unauthorized", "").header("WWW-Authenticate", challenge);
            }
            if kind == "blobs" {
                return answer("307 Temporary Redirect", "").header(
                    "Location",
                    format!("https://localhost:{blob_port}/{repository}/{reference}"),
                );
            }
            let manifest = manifest(repository);
            let digest = digest_of(&manifest);
            answer("200 OK", manifest)
                .header("Content-Type", "application/vnd.oci.image.manifest.v1+json")
                .header("Docker-Content-Digest", digest)
        });
        *listener_port.lock().unwrap() = port;

        Registry {
            host: format!("127.0.0.1:{port}"),
            blob_requests,
        }
    }

    /// The digest of the image in `repository`.
    pub fn digest(&self, repository: &str) -> String {
        digest_of(&manifest(repository))
    }
}
