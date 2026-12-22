//! containerd's garbage collection, forced, and what it left.

use containerd_client::services::v1::leases_client::LeasesClient;
use containerd_client::services::v1::snapshots::StatSnapshotRequest;
use containerd_client::services::v1::snapshots::snapshots_client::SnapshotsClient;
use containerd_client::services::v1::{CreateRequest, DeleteRequest};
use containerd_client::tonic::Request;
use containerd_client::{connect, with_namespace};
use origin_container_supervisor::image::containerd::{NAMESPACE, SNAPSHOTTER};

/// Has containerd at `socket` collect garbage now: a lease deleted
/// synchronously is answered once the collection is done.
pub async fn collect(socket: &str) {
    let mut leases = LeasesClient::new(connect(socket).await.unwrap());
    let id = format!("origin-gc-test-{}", std::process::id());
    leases
        .create(with_namespace!(
            CreateRequest {
                id: id.clone(),
                labels: Default::default(),
            },
            NAMESPACE
        ))
        .await
        .unwrap();
    leases
        .delete(with_namespace!(DeleteRequest { id, sync: true }, NAMESPACE))
        .await
        .unwrap();
}

/// Panics unless the snapshot `key` is there.
pub async fn assert_snapshot(socket: &str, key: &str) {
    let stat = SnapshotsClient::new(connect(socket).await.unwrap())
        .stat(with_namespace!(
            StatSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_string(),
                key: key.to_string(),
            },
            NAMESPACE
        ))
        .await;
    assert!(stat.is_ok(), "the snapshot was collected: {stat:?}");
}
