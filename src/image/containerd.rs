//! Pulls an image through containerd's gRPC API.
//!
//! The image OS has no `ctr` and no shell, so the supervisor speaks to
//! containerd's socket itself: the transfer service fetches the image from
//! the registry into the content store, and the images service says which
//! digest the reference resolved to.
//!
//! Credentials of a private registry are not part of the request. containerd
//! asks for them over a stream the client opens (`RegistryResolver`'s
//! `auth_stream`), naming the host it wants them for, and only the registry's
//! own host is answered with them. The stream lives as long as the pull.

use std::env::consts;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use containerd_client::services::v1::images_client::ImagesClient;
use containerd_client::services::v1::streaming_client::StreamingClient;
use containerd_client::services::v1::transfer_client::TransferClient;
use containerd_client::services::v1::{
    GetImageRequest, StreamInit, TransferOptions, TransferRequest,
};
use containerd_client::tonic::transport::Channel;
use containerd_client::tonic::{Request, Status, Streaming};
use containerd_client::types::Platform;
use containerd_client::types::transfer::{
    AuthRequest, AuthResponse, AuthType, ImageStore, OciRegistry, RegistryResolver,
    UnpackConfiguration,
};
use containerd_client::{connect, to_any, with_namespace};
use prost::{Message, Name};
use prost_types::Any;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::ReceiverStream;

use super::credentials::Credential;
use super::{ImagePuller, PullError};
use crate::image::reference::Reference;

/// containerd's socket on the container OS.
pub const SOCKET: &str = "/run/containerd/containerd.sock";
/// The containerd namespace everything of the supervisor lives in.
pub const NAMESPACE: &str = "origin";
/// The snapshotter the images are unpacked with, and the containers run on.
pub const SNAPSHOTTER: &str = "overlayfs";

pub struct ContainerdPuller {
    runtime: Runtime,
    socket: PathBuf,
}

impl ContainerdPuller {
    pub fn new(socket: impl Into<PathBuf>) -> io::Result<Self> {
        Ok(ContainerdPuller {
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
            socket: socket.into(),
        })
    }

    async fn pull_async(
        &self,
        reference: &Reference,
        credential: Option<&Credential>,
    ) -> Result<String, PullError> {
        // A connection per pull: containerd may have restarted since the last.
        let channel = connect(&self.socket).await.map_err(|error| {
            PullError::new(format!(
                "cannot reach containerd at {}: {error}",
                self.socket.display()
            ))
        })?;
        let name = reference.to_string();
        let platform = host_platform();
        let auth = match credential {
            Some(credential) => Some(
                AuthStream::open(channel.clone(), &reference.registry, credential.clone())
                    .await
                    .map_err(|status| failed("pass the registry's credentials for", &status))?,
            ),
            None => None,
        };

        let source = OciRegistry {
            reference: name.clone(),
            resolver: Some(RegistryResolver {
                // HTTPS only. containerd would otherwise try plain HTTP for
                // a local registry.
                default_scheme: "https".to_string(),
                auth_stream: auth.as_ref().map(|a| a.id.clone()).unwrap_or_default(),
                ..Default::default()
            }),
        };
        let destination = ImageStore {
            name: name.clone(),
            platforms: vec![platform.clone()],
            // Unpacked now, so that a start only has to put a snapshot on it.
            unpacks: vec![UnpackConfiguration {
                platform: Some(platform),
                snapshotter: SNAPSHOTTER.to_string(),
            }],
            ..Default::default()
        };
        let request = TransferRequest {
            source: Some(to_any(&source)),
            destination: Some(to_any(&destination)),
            options: Some(TransferOptions::default()),
        };
        let transferred = TransferClient::new(channel.clone())
            .transfer(with_namespace!(request, NAMESPACE))
            .await;
        if let Some(auth) = auth {
            auth.close().await;
        }
        transferred.map_err(|status| failed("pull", &status))?;

        let image = ImagesClient::new(channel)
            .get(with_namespace!(
                GetImageRequest { name: name.clone() },
                NAMESPACE
            ))
            .await
            .map_err(|status| failed("look up", &status))?
            .into_inner()
            .image;
        image
            .and_then(|image| image.target)
            .map(|target| target.digest)
            .filter(|digest| !digest.is_empty())
            .ok_or_else(|| PullError::new(format!("containerd has no digest for {name}")))
    }
}

impl ImagePuller for ContainerdPuller {
    fn pull(
        &mut self,
        reference: &Reference,
        credential: Option<&Credential>,
    ) -> Result<String, PullError> {
        self.runtime
            .block_on(self.pull_async(reference, credential))
    }
}

/// The stream containerd asks for a pull's credentials on, and the task that
/// answers it. The task owns the credentials.
struct AuthStream {
    id: String,
    answering: JoinHandle<()>,
}

impl AuthStream {
    async fn open(
        channel: Channel,
        registry: &str,
        credential: Credential,
    ) -> Result<Self, Status> {
        let id = stream_id();
        let (sender, receiver) = mpsc::channel::<Any>(1);
        // Queued before the call: containerd answers it only after reading it.
        sender
            .send(to_any(&StreamInit { id: id.clone() }))
            .await
            .map_err(|_| Status::internal("the stream is closed"))?;
        let mut requests: Streaming<Any> = StreamingClient::new(channel)
            .stream(with_namespace!(ReceiverStream::new(receiver), NAMESPACE))
            .await?
            .into_inner();
        // The acknowledgement: the stream is registered under its id.
        requests
            .message()
            .await?
            .ok_or_else(|| Status::internal("containerd closed the stream"))?;

        let registry = registry.to_string();
        let answering = tokio::spawn(async move {
            while let Ok(Some(request)) = requests.message().await {
                // containerd waits for an answer to each request.
                let host = auth_request(&request)
                    .map(|request| request.host)
                    .unwrap_or_default();
                let answer = answer(&host, &registry, &credential);
                if sender.send(to_any(&answer)).await.is_err() {
                    break;
                }
            }
        });
        Ok(AuthStream { id, answering })
    }

    /// Ends the stream; the credentials are dropped when this returns.
    async fn close(self) {
        self.answering.abort();
        // Its only error is the abort.
        let _ = self.answering.await;
    }
}

/// containerd names the type in an `Any` by its full name alone, which
/// `Any::to_msg` refuses: it wants a URL with a slash.
fn auth_request(any: &Any) -> Option<AuthRequest> {
    if any.type_url.rsplit('/').next() != Some(AuthRequest::full_name().as_str()) {
        return None;
    }
    AuthRequest::decode(any.value.as_slice()).ok()
}

/// An id no other stream in containerd has.
fn stream_id() -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "origin-credentials-{}-{now}-{}",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    )
}

/// The credentials if containerd asks for them for the registry's own host,
/// nothing for any other, such as a blob store it was redirected to.
fn answer(host: &str, registry: &str, credential: &Credential) -> AuthResponse {
    // containerd asks for the host it sends requests to, which for the Hub is
    // not the name in references.
    let own = match registry {
        "docker.io" => "registry-1.docker.io",
        other => other,
    };
    if !host.eq_ignore_ascii_case(own) {
        return AuthResponse::default();
    }
    AuthResponse {
        auth_type: AuthType::Credentials.into(),
        username: credential.username().to_string(),
        secret: credential.password().to_string(),
        ..Default::default()
    }
}

/// The registry's error comes in the status message; the code adds nothing a
/// customer can act on.
fn failed(what: &str, status: &Status) -> PullError {
    PullError::new(format!(
        "containerd could not {what} the image: {}",
        status.message()
    ))
}

/// The platform of the host, in OCI's names.
fn host_platform() -> Platform {
    Platform {
        os: "linux".to_string(),
        architecture: oci_architecture(consts::ARCH).to_string(),
        ..Default::default()
    }
}

pub fn oci_architecture(arch: &str) -> &str {
    match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn architectures_are_named_as_oci_does() {
        assert_eq!(oci_architecture("x86_64"), "amd64");
        assert_eq!(oci_architecture("aarch64"), "arm64");
        assert_eq!(oci_architecture("riscv64"), "riscv64");
    }

    #[test]
    fn only_the_registrys_own_host_gets_the_credentials() {
        let credential = Credential::new("alice", "s3cret");
        for (host, registry) in [
            ("registry.example.com", "registry.example.com"),
            ("registry.example.com:5000", "registry.example.com:5000"),
            ("registry-1.docker.io", "docker.io"),
        ] {
            let answer = answer(host, registry, &credential);
            assert_eq!(answer.auth_type(), AuthType::Credentials, "{host}");
            assert_eq!(
                (answer.username.as_str(), answer.secret.as_str()),
                ("alice", "s3cret")
            );
        }
        for (host, registry) in [
            ("blobs.registry.example.com", "registry.example.com"),
            ("registry.example.com:9000", "registry.example.com"),
            ("registry.example.com", "registry.example.com:5000"),
            ("production.cloudflare.docker.com", "docker.io"),
            ("", "registry.example.com"),
        ] {
            let answer = answer(host, registry, &credential);
            assert_eq!(answer, AuthResponse::default(), "{host}");
        }
    }

    #[test]
    fn a_request_is_read_as_containerd_names_it() {
        let request = AuthRequest {
            host: "registry.example.com".to_string(),
            ..Default::default()
        };
        let any = |type_url: &str| Any {
            type_url: type_url.to_string(),
            value: request.encode_to_vec(),
        };
        for type_url in [
            "containerd.types.transfer.AuthRequest",
            "type.googleapis.com/containerd.types.transfer.AuthRequest",
        ] {
            assert_eq!(auth_request(&any(type_url)), Some(request.clone()));
        }
        assert_eq!(
            auth_request(&any("containerd.types.transfer.AuthResponse")),
            None
        );
    }

    #[test]
    fn an_unreachable_socket_is_a_pull_error_that_names_it() {
        let mut puller = ContainerdPuller::new("/nonexistent/containerd.sock").unwrap();
        let reference =
            Reference::from_image_ref(&crate::config::parse::parse_image_ref("nginx").unwrap());
        let error = puller.pull(&reference, None).unwrap_err();
        assert!(
            error.to_string().contains("/nonexistent/containerd.sock"),
            "{error}"
        );
    }
}
