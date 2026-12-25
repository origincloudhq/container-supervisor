//! A snapshot on more layers than any image the tests pull has, made with
//! containerd's snapshotter alone.

use std::fs;
use std::path::PathBuf;

use containerd_client::services::v1::snapshots::CommitSnapshotRequest;
use containerd_client::services::v1::snapshots::snapshots_client::SnapshotsClient;
use containerd_client::tonic::Request;
use containerd_client::types::Mount;
use containerd_client::{connect, with_namespace};
use origin_container_supervisor::image::containerd::{NAMESPACE, SNAPSHOTTER};
use origin_container_supervisor::run::containerd::Containerd;

pub struct Layered {
    /// The snapshots, each one's parent before it.
    keys: Vec<String>,
    /// Those of the snapshot on top of them all.
    pub mounts: Vec<Mount>,
}

/// The directory a snapshot's writes go to: an overlay's `upperdir`, or the
/// source of the bind that a snapshot without a parent is.
fn upper_dir(mounts: &[Mount]) -> PathBuf {
    mounts[0]
        .options
        .iter()
        .find_map(|option| option.strip_prefix("upperdir="))
        .unwrap_or(&mounts[0].source)
        .into()
}

/// `count` layers, the bottom one with an `/etc/passwd` and the top one with
/// an `/etc/group`, and a snapshot on them.
pub async fn layered(socket: &str, count: usize) -> Layered {
    let containerd = Containerd::connect(socket.as_ref()).await.unwrap();
    let mut snapshots = SnapshotsClient::new(connect(socket).await.unwrap());
    let prefix = format!("origin-layers-test-{}", std::process::id());
    let mut keys: Vec<String> = Vec::new();
    for layer in 0..count {
        let active = format!("{prefix}-active-{layer}");
        let parent = keys.last().map_or("", String::as_str);
        let mounts = containerd.prepare_snapshot(&active, parent).await.unwrap();
        let etc = upper_dir(&mounts).join("etc");
        fs::create_dir_all(&etc).unwrap();
        if layer == 0 {
            fs::write(etc.join("passwd"), "bottom\n").unwrap();
        }
        if layer == count - 1 {
            fs::write(etc.join("group"), "top\n").unwrap();
        }
        let name = format!("{prefix}-{layer}");
        snapshots
            .commit(with_namespace!(
                CommitSnapshotRequest {
                    snapshotter: SNAPSHOTTER.to_string(),
                    name: name.clone(),
                    key: active,
                    labels: [("containerd.io/gc.root".to_string(), "true".to_string())].into(),
                },
                NAMESPACE
            ))
            .await
            .unwrap();
        keys.push(name);
    }
    let top = format!("{prefix}-top");
    let parent = keys.last().map_or("", String::as_str);
    let mounts = containerd.prepare_snapshot(&top, parent).await.unwrap();
    keys.push(top);
    Layered { keys, mounts }
}

impl Layered {
    pub async fn remove(&self, socket: &str) {
        let containerd = Containerd::connect(socket.as_ref()).await.unwrap();
        // A parent cannot go before its child.
        for key in self.keys.iter().rev() {
            containerd.remove_previous(key).await.unwrap();
        }
    }
}
