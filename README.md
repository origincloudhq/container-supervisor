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
and refuses a device with any other signature, which it never formats. Running
the container lands in later changes.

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

CI runs the last three on every pull request and on `main`.

## Security

To report a vulnerability, see [SECURITY.md](SECURITY.md).

## License

Apache-2.0, see [LICENSE](LICENSE).
