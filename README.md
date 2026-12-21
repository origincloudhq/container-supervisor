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

CI runs the last three on every pull request and on `main`, and checks that the
release build is reproducible (see [Releasing](#releasing)).

## Releasing

A release is a version tag, `vX.Y.Z` (or `vX.Y.Z-<suffix>` for a prerelease such
as `v0.2.0-rc.1`, which is never the latest and doesn't enter the apt suite).
It produces:

- `origin-container-supervisor`, the static binary
  (`x86_64-unknown-linux-musl`);
- `origin-container-supervisor_<version>_amd64.deb`, the Debian 13 package: the
  binary in `/usr/bin` and the systemd unit
  `origin-container-supervisor.service` (after `network-online.target` and
  `containerd.service`, `Restart=on-failure`, a stop timeout of 60 seconds,
  longer than the container's 30-second grace period). The package does not
  enable the unit; the container OS image does, with a systemd preset. A
  prerelease's package version has its suffix behind `~`, so `0.2.0-rc.1` is
  packaged as `0.2.0~rc.1`;
- `SHA256SUMS` over both.

They are attached to the GitHub release, and the package is published to
`packages.origincloud.eu`, where the container OS image installs a pinned
version of it.

To make a release:

1. Bump `version` in `Cargo.toml` (and `Cargo.lock`) in a pull request, and
   merge it.
2. Tag that commit of `main` and push the tag:
   `git tag vX.Y.Z && git push origin vX.Y.Z`.

The [Release workflow](.github/workflows/release.yml) refuses a tag that isn't
on `main` or whose version isn't `Cargo.toml`'s, builds twice and stops unless
both builds are byte-identical, creates the release, and then starts the
publication and waits for it. If only the publication failed, rerun that job:
what was published already with the same bytes is skipped. A published version
is immutable; a mistake is fixed in a new version.

The build is reproducible: the toolchain and the dependencies are pinned
(`rust-toolchain.toml`, `Cargo.lock`, `--locked`), paths are remapped,
`SOURCE_DATE_EPOCH` is the commit's time, and the package has fixed modification
times and root ownership. CI checks it on every pull request
(`release/check-reproducible.sh`), and you can rebuild a release yourself and
compare it with the published `SHA256SUMS`:

```sh
git checkout vX.Y.Z
release/assemble.sh out   # needs protoc, and the musl target (rustup installs it from rust-toolchain.toml)
cat out/SHA256SUMS
```

The publication needs, as repository settings (an organization owner sets them):

- the variable `PACKAGES_DISPATCH_APP_ID` and the secret
  `PACKAGES_DISPATCH_APP_PRIVATE_KEY`: the GitHub App that may start the
  package archive's publish workflow, the same one the other Origin packages'
  release workflows use;
- the variable `PACKAGES_PUBLISHER_REPOSITORY`: the name, within this
  organization, of the repository that publishes to `packages.origincloud.eu`;
- an entry for `origincloudhq/container-supervisor` and the package
  `origin-container-supervisor` in the publisher's list of producers, which
  decides what a repository may publish.

## Security

To report a vulnerability, see [SECURITY.md](SECURITY.md).

## License

Apache-2.0, see [LICENSE](LICENSE).
