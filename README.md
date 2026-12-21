# origin-container-supervisor

The one program of Origin Cloud's container OS (`origin-linux-13-container`,
built in [origincloudhq/origin-linux](https://github.com/origincloudhq/origin-linux))
that is Origin's own. It is a Rust daemon that reads the instance's image
configuration from the metadata service, prepares what the container needs,
runs exactly one container through containerd and keeps it running.

It is public because it runs in your instance: you can read what runs there,
and the image's SBOM points at this source, which anyone can build.

## What it does

- Runs **one container per instance**, on the **host network**.
- Reads the instance's image configuration from the metadata service,
  `GET /origin/v1/image-config`.
- Prepares what the container needs, starts it through containerd, and keeps
  it running.

## What it does not do

- It runs no second container, and it is not an orchestrator or a scheduler.
- It gives the container no network of its own: no port mapping, no bridge.
- It does not pull configuration from anywhere but the instance's metadata
  service.

## Status

The daemon is being built in parts. It reads and understands its block from the
metadata service and writes its messages to the serial console (`/dev/ttyS0`);
it pulls the block's image through containerd's gRPC API, by digest, or
by a tag resolved once per instance and recorded under `/var/lib/origin/`, and
writes the digest that runs to the console; refusals (a family that is not a container OS family, an unknown schema
version, a field it does not support yet) are written there too, and it keeps
running instead of exiting into a restart loop. It then waits for each volume
of `volumeMounts` (`/dev/disk/by-id/virtio-<volume id>`), gives a blank one an
ext4 file system, mounts ext4 and XFS at `/var/lib/origin/volumes/<volume id>`
and refuses a device with any other signature, which it never formats. It then
runs the container through containerd's gRPC API (namespace `origin`, runc,
the pulled digest, a snapshot made afresh for each start): on the host's
network, in its own PID, mount, IPC and UTS namespaces, with containerd's
default capabilities and Docker's default seccomp profile, never privileged.
`command`/`args`, `env`, `workingDir` and `user` replace or extend the image's
as Docker does, inline `files` are written to a tmpfs under `/run` and bound
read-only, volumes are bound from `/var/lib/origin/volumes/<volume id>`, and
the container's stdout and stderr go to journald (the stream is the
`CONTAINER_STREAM` field) and to the serial console, prefixed with the stream.
It then keeps the container running as `restartPolicy` says: `ALWAYS` restarts it
on any exit, `ON_FAILURE` on a non-zero one, each after a delay that doubles
from one second to five minutes and starts over once the container has run for
ten minutes (a start that fails, and a failed pull, use the same delays). With
`NEVER`, or when `ON_FAILURE` sees exit code 0, it writes why to the console and
powers the instance off with `poweroff`. On `SIGTERM`, the OS shutting down, the
container gets `SIGTERM`, 30 seconds to stop, then `SIGKILL`, and the supervisor
ends after it; the systemd unit's `TimeoutStopSec` must be longer than that.

## Build and test

You need the Rust toolchain in [`rust-toolchain.toml`](rust-toolchain.toml);
`rustup` installs it on the first `cargo` call, and `protoc` (Debian:
`protobuf-compiler`) must be on the `PATH`: the containerd client compiles
containerd's protobuf files.

```sh
cargo build --locked --release   # target/release/origin-container-supervisor
cargo test --locked
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
```

CI runs the last three on every pull request and on `main`. It also starts a
pinned containerd and runs `tests/containerd.rs` against it, which runs real
containers; the test is ignored by default because it needs root, containerd,
runc and a registry:

```sh
sudo ORIGIN_TEST_CONTAINERD_SOCKET=/run/containerd/containerd.sock \
  "$(command -v cargo)" test --test containerd -- --ignored
```

## Security

To report a vulnerability, see [SECURITY.md](SECURITY.md).

## License

Apache-2.0, see [LICENSE](LICENSE).
