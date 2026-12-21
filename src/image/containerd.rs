//! Pulls an image through containerd's gRPC API.
//!
//! The image OS has no `ctr` and no shell, so the supervisor speaks to
//! containerd's socket itself: the transfer service fetches the image from
//! the registry into the content store, and the images service says which
//! digest the reference resolved to.

use std::env::consts;
use std::io;
use std::path::PathBuf;

use containerd_client::services::v1::images_client::ImagesClient;
use containerd_client::services::v1::transfer_client::TransferClient;
use containerd_client::services::v1::{GetImageRequest, TransferOptions, TransferRequest};
use containerd_client::tonic::{Request, Status};
use containerd_client::types::Platform;
use containerd_client::types::transfer::{
    ImageStore, OciRegistry, RegistryResolver, UnpackConfiguration,
};
use containerd_client::{connect, to_any, with_namespace};
use tokio::runtime::Runtime;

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

    async fn pull_async(&self, reference: &Reference) -> Result<String, PullError> {
        // A connection per pull: containerd may have restarted since the last.
        let channel = connect(&self.socket).await.map_err(|error| {
            PullError::new(format!(
                "cannot reach containerd at {}: {error}",
                self.socket.display()
            ))
        })?;
        let name = reference.to_string();
        let platform = host_platform();

        let source = OciRegistry {
            reference: name.clone(),
            resolver: Some(RegistryResolver {
                // HTTPS only. containerd would otherwise try plain HTTP for
                // a local registry.
                default_scheme: "https".to_string(),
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
        TransferClient::new(channel.clone())
            .transfer(with_namespace!(request, NAMESPACE))
            .await
            .map_err(|status| failed("pull", &status))?;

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
    fn pull(&mut self, reference: &Reference) -> Result<String, PullError> {
        self.runtime.block_on(self.pull_async(reference))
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
    fn an_unreachable_socket_is_a_pull_error_that_names_it() {
        let mut puller = ContainerdPuller::new("/nonexistent/containerd.sock").unwrap();
        let reference =
            Reference::from_image_ref(&crate::config::parse::parse_image_ref("nginx").unwrap());
        let error = puller.pull(&reference).unwrap_err();
        assert!(
            error.to_string().contains("/nonexistent/containerd.sock"),
            "{error}"
        );
    }
}
