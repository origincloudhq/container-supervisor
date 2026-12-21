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

The repository is set up; the daemon itself lands in later changes. For now the
binary only answers `--version`.

## Build and test

You need the Rust toolchain in [`rust-toolchain.toml`](rust-toolchain.toml);
`rustup` installs it on the first `cargo` call.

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
