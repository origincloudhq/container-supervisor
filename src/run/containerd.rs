//! The container's life in containerd, through its gRPC API: the image's
//! config from the content store, a snapshot for the container's file
//! system, the container, its task, and the wait for the task to exit.

use std::path::Path;

use containerd_client::services::v1::snapshots::snapshots_client::SnapshotsClient;
use containerd_client::services::v1::snapshots::{PrepareSnapshotRequest, RemoveSnapshotRequest};
use containerd_client::services::v1::{
    Container, CreateContainerRequest, CreateTaskRequest, DeleteContainerRequest,
    DeleteTaskRequest, GetImageRequest, GetRequest, KillRequest, ReadContentRequest, StartRequest,
    WaitRequest, container::Runtime, containers_client::ContainersClient,
    content_client::ContentClient, images_client::ImagesClient, tasks_client::TasksClient,
};
use containerd_client::tonic::transport::Channel;
use containerd_client::tonic::{Code, Request, Status};
use containerd_client::types::Mount;
use containerd_client::{connect, with_namespace};
use prost_types::Any;
use serde_json::Value;

use super::RunError;
use super::image_config::{Document, ImageSettings, parse_document, parse_settings};
use crate::image::containerd::{NAMESPACE, SNAPSHOTTER, oci_architecture};

const RUNTIME: &str = "io.containerd.runc.v2";
/// The label that makes containerd's garbage collector keep an object that
/// nothing else refers to.
const GC_ROOT: &str = "containerd.io/gc.root";
const SPEC_TYPE: &str = "types.containerd.io/opencontainers/runtime-spec/1/Spec";
/// An image's manifest and config are small; this is a bound, not a size.
const MAX_BLOB: usize = 4 << 20;
const SIGKILL: u32 = 9;
/// `Status::STOPPED` of containerd's process status.
const TASK_STOPPED: i32 = 3;

pub struct Containerd {
    channel: Channel,
}

fn status(what: &str, status: &Status) -> RunError {
    RunError::new(format!("containerd could not {what}: {}", status.message()))
}

fn absent(status: &Status) -> bool {
    status.code() == Code::NotFound
}

impl Containerd {
    pub async fn connect(socket: &Path) -> Result<Self, RunError> {
        let channel = connect(socket).await.map_err(|error| {
            RunError::new(format!(
                "cannot reach containerd at {}: {error}",
                socket.display()
            ))
        })?;
        Ok(Containerd { channel })
    }

    /// Removes what an earlier start left: its task (killed if it still
    /// runs), its container and its snapshot. Whatever is not there is fine.
    pub async fn remove_previous(&self, id: &str) -> Result<(), RunError> {
        let mut tasks = TasksClient::new(self.channel.clone());
        // A task of a supervisor that died is still running: stop it first.
        // The errors of a task that is already stopped or gone do not matter.
        let _ = tasks
            .kill(with_namespace!(
                KillRequest {
                    container_id: id.to_string(),
                    exec_id: String::new(),
                    signal: SIGKILL,
                    all: true,
                },
                NAMESPACE
            ))
            .await;
        let _ = tasks
            .wait(with_namespace!(
                WaitRequest {
                    container_id: id.to_string(),
                    exec_id: String::new(),
                },
                NAMESPACE
            ))
            .await;
        match tasks
            .delete(with_namespace!(
                DeleteTaskRequest {
                    container_id: id.to_string(),
                },
                NAMESPACE
            ))
            .await
        {
            Ok(_) => {}
            Err(error) if absent(&error) => {}
            Err(error) => return Err(status("delete the previous task", &error)),
        }

        match ContainersClient::new(self.channel.clone())
            .delete(with_namespace!(
                DeleteContainerRequest { id: id.to_string() },
                NAMESPACE
            ))
            .await
        {
            Ok(_) => {}
            Err(error) if absent(&error) => {}
            Err(error) => return Err(status("delete the previous container", &error)),
        }

        match SnapshotsClient::new(self.channel.clone())
            .remove(with_namespace!(
                RemoveSnapshotRequest {
                    snapshotter: SNAPSHOTTER.to_string(),
                    key: id.to_string(),
                },
                NAMESPACE
            ))
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if absent(&error) => Ok(()),
            Err(error) => Err(status("remove the previous snapshot", &error)),
        }
    }

    async fn blob(&self, digest: &str) -> Result<Vec<u8>, RunError> {
        let mut stream = ContentClient::new(self.channel.clone())
            .read(with_namespace!(
                ReadContentRequest {
                    digest: digest.to_string(),
                    offset: 0,
                    size: 0,
                },
                NAMESPACE
            ))
            .await
            .map_err(|error| status(&format!("read {digest}"), &error))?
            .into_inner();
        let mut data = Vec::new();
        while let Some(chunk) = stream
            .message()
            .await
            .map_err(|error| status(&format!("read {digest}"), &error))?
        {
            data.extend_from_slice(&chunk.data);
            if data.len() > MAX_BLOB {
                return Err(RunError::new(format!("{digest} is too large for a config")));
            }
        }
        Ok(data)
    }

    /// The settings of the host's build of `image`, a name in the image store.
    pub async fn image_settings(&self, image: &str) -> Result<ImageSettings, RunError> {
        let target = ImagesClient::new(self.channel.clone())
            .get(with_namespace!(
                GetImageRequest {
                    name: image.to_string(),
                },
                NAMESPACE
            ))
            .await
            .map_err(|error| status(&format!("find image {image}"), &error))?
            .into_inner()
            .image
            .and_then(|image| image.target)
            .ok_or_else(|| RunError::new(format!("containerd has no image {image}")))?;

        let (os, arch) = ("linux", oci_architecture(std::env::consts::ARCH));
        let mut digest = target.digest;
        // An index names the manifests; a manifest names the config.
        let config = loop {
            let document = self.blob(&digest).await?;
            match parse_document(&document, os, arch).map_err(RunError::from)? {
                Document::Index { manifest } => digest = manifest,
                Document::Manifest { config } => break config,
            }
        };
        parse_settings(&self.blob(&config).await?).map_err(RunError::from)
    }

    /// A writable snapshot on top of the image's layers: the container's
    /// file system, and the mounts that make it visible.
    ///
    /// Until [`Self::create_container`] nothing refers to it, and containerd
    /// collects garbage whenever something was deleted, so it is made a root
    /// of its own. [`Self::remove_previous`] removes it.
    pub async fn prepare_snapshot(&self, key: &str, parent: &str) -> Result<Vec<Mount>, RunError> {
        let response = SnapshotsClient::new(self.channel.clone())
            .prepare(with_namespace!(
                PrepareSnapshotRequest {
                    snapshotter: SNAPSHOTTER.to_string(),
                    key: key.to_string(),
                    parent: parent.to_string(),
                    labels: [(GC_ROOT.to_string(), "true".to_string())].into(),
                },
                NAMESPACE
            ))
            .await
            .map_err(|error| status("prepare the container's snapshot", &error))?;
        Ok(response.into_inner().mounts)
    }

    pub async fn create_container(
        &self,
        id: &str,
        image: &str,
        spec: &Value,
    ) -> Result<(), RunError> {
        let container = Container {
            id: id.to_string(),
            image: image.to_string(),
            runtime: Some(Runtime {
                name: RUNTIME.to_string(),
                options: None,
            }),
            spec: Some(Any {
                type_url: SPEC_TYPE.to_string(),
                value: serde_json::to_vec(spec).map_err(RunError::other)?,
            }),
            snapshotter: SNAPSHOTTER.to_string(),
            snapshot_key: id.to_string(),
            ..Default::default()
        };
        ContainersClient::new(self.channel.clone())
            .create(with_namespace!(
                CreateContainerRequest {
                    container: Some(container),
                },
                NAMESPACE
            ))
            .await
            .map_err(|error| status("create the container", &error))?;
        Ok(())
    }

    /// Creates and starts the container's task, its output going to the
    /// FIFOs.
    pub async fn start_task(
        &self,
        id: &str,
        rootfs: Vec<Mount>,
        stdout: &Path,
        stderr: &Path,
    ) -> Result<(), RunError> {
        let mut tasks = TasksClient::new(self.channel.clone());
        tasks
            .create(with_namespace!(
                CreateTaskRequest {
                    container_id: id.to_string(),
                    rootfs,
                    stdout: stdout.to_string_lossy().into_owned(),
                    stderr: stderr.to_string_lossy().into_owned(),
                    ..Default::default()
                },
                NAMESPACE
            ))
            .await
            .map_err(|error| status("create the task", &error))?;
        tasks
            .start(with_namespace!(
                StartRequest {
                    container_id: id.to_string(),
                    exec_id: String::new(),
                },
                NAMESPACE
            ))
            .await
            .map_err(|error| status("start the task", &error))?;
        Ok(())
    }

    /// Waits for the task to exit and removes it. Answers its exit status:
    /// the code, or 128 plus the signal that killed it.
    pub async fn wait_and_delete_task(&self, id: &str) -> Result<u32, RunError> {
        let mut tasks = TasksClient::new(self.channel.clone());
        let exit = tasks
            .wait(with_namespace!(
                WaitRequest {
                    container_id: id.to_string(),
                    exec_id: String::new(),
                },
                NAMESPACE
            ))
            .await
            .map_err(|error| status("wait for the task", &error))?
            .into_inner()
            .exit_status;
        tasks
            .delete(with_namespace!(
                DeleteTaskRequest {
                    container_id: id.to_string(),
                },
                NAMESPACE
            ))
            .await
            .map_err(|error| status("delete the task", &error))?;
        Ok(exit)
    }

    /// Sends `signal` to the task's init process, or to every process of the
    /// container. A task that is gone is not an error.
    pub async fn signal_task(&self, id: &str, signal: u32, all: bool) -> Result<(), RunError> {
        match TasksClient::new(self.channel.clone())
            .kill(with_namespace!(
                KillRequest {
                    container_id: id.to_string(),
                    exec_id: String::new(),
                    signal,
                    all,
                },
                NAMESPACE
            ))
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if absent(&error) => Ok(()),
            Err(error) => Err(status("signal the task", &error)),
        }
    }

    /// Whether the container's task exists and has not stopped.
    pub async fn task_running(&self, id: &str) -> Result<bool, RunError> {
        match TasksClient::new(self.channel.clone())
            .get(with_namespace!(
                GetRequest {
                    container_id: id.to_string(),
                    exec_id: String::new(),
                },
                NAMESPACE
            ))
            .await
        {
            Ok(response) => Ok(response
                .into_inner()
                .process
                .is_some_and(|process| process.status != TASK_STOPPED)),
            Err(error) if absent(&error) => Ok(false),
            Err(error) => Err(status("look at the task", &error)),
        }
    }
}
