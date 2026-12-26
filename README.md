# origin-container-supervisor

The one program of Origin Cloud's container OS (`origin-linux-13-container`,
built in [origincloudhq/origin-linux](https://github.com/origincloudhq/origin-linux))
that is Origin's own. It is a Rust daemon that reads the instance's image
configuration from the metadata service, prepares what the container needs,
runs one container through containerd, with its sidecars if it names any, and
keeps it running.

It is public because it runs in your instance: you can read what runs there,
and the image's SBOM points at this source, which anyone can build.

## What it does

- Runs **one container per instance**, on the **host network**, and beside it
  the [sidecars](#sidecars) the configuration names, at most four.
- Reads the instance's image configuration from the metadata service,
  `GET /origin/v1/image-config`.
- Prepares what the container needs, starts it through containerd, and keeps
  it running.
- Ships the instance's logs to a log group, if the configuration names one, see
  [Logs](#logs).

## What it does not do

- It is not an orchestrator or a scheduler: the containers of an instance are a
  fixed list, with no dependencies to declare and nothing to schedule.
- It gives no container a network of its own: no port mapping, no bridge.
- It does not pull configuration from anywhere but the instance's metadata
  service. The values of the secrets the configuration names come from Secret
  Manager, see [Secrets](#secrets), and the objects it names from their
  buckets, see [Objects](#objects).

## Status

The daemon is being built in parts. It reads and understands its block from the
metadata service and writes its messages to the serial console (`/dev/ttyS0`);
it pulls the block's image through containerd's gRPC API, by digest, or
by a tag resolved once per instance and recorded under `/var/lib/origin/`, and
writes the digest that runs to the console; refusals (a family that is not a container OS family, a schema version other
than 1, 2 and 3) are written there too, and it keeps
running instead of exiting into a restart loop. It then waits for each volume
of `volumeMounts` (`/dev/disk/by-id/virtio-<volume id>`), gives a blank one an
ext4 file system, mounts ext4 and XFS at `/var/lib/origin/volumes/<volume id>`
and refuses a device with any other signature, which it never formats. It then
runs the container through containerd's gRPC API (namespace `origin`, runc,
the pulled digest, a snapshot made afresh for each start): on the host's
network, in its own PID, mount, IPC and UTS namespaces, with containerd's
default capabilities and Docker's default seccomp profile, never privileged.
`command`/`args`, `env`, `workingDir` and `user` replace or extend the image's
as Docker does, secret values are fetched as [Secrets](#secrets) describes and objects as
[Objects](#objects) does,
`files` are written to a tmpfs under `/run` and bound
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
ends after it and the sidecars; the systemd unit's `TimeoutStopSec` must be
longer than all of that.

## Schema versions

| Version | Fields |
|---|---|
| 1 | `image`, `command`, `args`, `env`, `files`, `volumeMounts`, `workingDir`, `user`, `restartPolicy`, `registryCredentials` |
| 2 | version 1 and [`sidecars`](#sidecars) |
| 3 | version 2 and [`logging`](#logs) |

A field of a later version than the block's is refused, as any unknown field
is.

## Sidecars

Containers that run beside the main container, for as long as it does, as
Kubernetes' sidecars (init containers with `restartPolicy: Always`) do. With
schema version 2 or later:

```json
{
  "image": "docker.io/library/app:1.2",
  "sidecars": [
    { "name": "proxy", "image": "docker.io/library/proxy:3.4",
      "env": { "UPSTREAM": "https://example.com" } }
  ]
}
```

- At most **4**. An empty list is the same as none.
- `name` is required, different for each sidecar, a file name of at most 63
  characters (no `/`, not `.` or `..`, no control characters) and not `main`.
- `image` is required. `command`, `args`, `env`, `files`, `user`, `workingDir`
  and `registryCredentials` are optional, with the form, the limits and the
  meaning they have for the main container. Anything else is refused,
  `volumeMounts` and `restartPolicy` included.
- All containers are on the host's network, so they reach each other on
  `127.0.0.1`. They share no file system and no PID namespace.
- **Start:** the sidecars start in the list's order, each once the one before it
  runs, and the main container once the last one runs. "Runs" means its
  process was started: a sidecar that isn't ready to serve yet is the main
  program's to retry. A sidecar that can't start (a failing pull, a missing
  secret) is reported and retried with the main container's delays, and holds
  back what comes after it. Once the main container has started, no sidecar's
  failure stops it.
- **Restart:** a sidecar is restarted whenever it exits, whatever its exit code
  and `restartPolicy`, with the same delays. Its exit restarts or stops no
  other container, and a restart of the main container restarts no sidecar.
- **Stop:** when the OS shuts down, the main container is stopped first, with
  its whole grace period while the sidecars still run. Then the sidecars, in
  reverse order: each gets `SIGTERM` once the one after it in the list is gone.
  All of them together have 15 seconds, then `SIGKILL`; one that takes all of
  it leaves none to those before it. When the main container ends for good, the
  sidecars are stopped the same way before the instance is powered off. A
  sidecar's program is PID 1 of its container: a signal it doesn't handle is
  ignored.
- A sidecar's tag is resolved once per instance, as the main image's is, and
  recorded by the sidecar's name.
- A sidecar's journal entries have `CONTAINER_NAME` set to its name, the main
  container's to `main`. On the serial console a sidecar's output is prefixed
  `proxy/stdout` or `proxy/stderr`, and the supervisor's messages about it
  `sidecar proxy:`. The main container's lines are prefixed `stdout` or
  `stderr`.

## Logs

The journal of the container OS is in RAM and the serial console keeps little:
both are gone with the instance. With schema version 3 of the container family,
the configuration can name a log group to keep the logs in:

```json
{ "logging": { "log_group": "//observability.origincloudapis.eu/projects/{project}/regions/{region}/logGroups/{log_group}" } }
```

Without it nothing is shipped. With it, these go to the log group:

- the stdout and stderr of the container and its sidecars, marked
  `log.iostream`, with `container.name` (`main` or the sidecar's name);
- the supervisor's own messages, which it then writes to the journal as well as
  to the console;
- every journal entry of priority `warning` or more severe, the kernel's
  included.

They are sent as OTLP/HTTP (protobuf, gzip) in batches to
`https://observability.{region}.origincloud.zone/v1/logs`, the region being the
log group's, with the header `x-origincloud-log-group` and the access token of
the instance's service account, which needs to be allowed to write to the
group. No static key is used, and no resource attribute names the instance: the
platform derives the resource from the credential.

- **The journal is the only buffer.** Shipping reads it from a remembered
  position, at most one batch ahead. An endpoint that is slow or gone never
  blocks or slows the container. When the journal wraps before entries are
  sent, one entry says how many were lost.
- `429`, `502`, `503`, `504` and no answer are retried, with delays doubling to
  five minutes and no sooner than `Retry-After` says.
- Any other refusal can't succeed: the batch is dropped and the console says
  so once, as it does for entries a partial success refuses. So a wrong log
  group or a missing permission loses what is refused, not the whole journal:
  the batches after it are held back with the same doubling delays.
- When the OS shuts down, what is left is sent after the containers have
  stopped, for at most 10 seconds.
- What the container prints is shipped as it is. The supervisor puts no secret
  value and no token into a message or a request's body.

A batch that was answered but whose position could not be saved before the
supervisor ended is sent again.

The reading, batching and sending are the crate
[`origin-log-shipper`](crates/log-shipper), which knows nothing of the
supervisor.

## Private registries

`registryCredentials` is a secret version's full name, as in
[Secrets](#secrets); its payload is a Docker config JSON:

```json
{ "auths": { "registry.example.com": { "auth": "<base64 of user:password>" } } }
```

- An entry has `auth`, or `username` and `password`. An `identitytoken` is
  refused.
- `credHelpers` and `credsStore` are not supported; a config that has only
  those is refused. `docker login` writes such a config when a credential
  store is set up, so check that the entry has an `auth`.
- Only the entry of the image's own registry is used, matched by host and
  port. A key may have a scheme or a path, as Docker writes them
  (`https://registry.example.com/v2/`); Docker Hub's may be `docker.io`,
  `index.docker.io` or `https://index.docker.io/v1/`. Without an entry for the
  registry the console says so and the image is pulled without credentials.

The secret is read before every pull, retries included, so a corrected version
takes effect without a reboot. containerd is given the credentials over its
API for that pull only, when it asks for them for the registry's host, and
they are not written to the disk. Basic authentication and a registry's token
server both work. containerd's HTTP client itself keeps the `Authorization`
header when the registry redirects to a subdomain or another port of its own
host name; a redirect to any other host gets none. A secret that cannot be read, or is not such a config, stops
the pull: the console names `registryCredentials` and why, and the pull is
retried with the restart delays.

## Secrets

An `env` value may be `{"secret": "<secret version>"}`, and a `files` entry may
have `secret` instead of `content`. A reference is a secret version's full
name,
`//secretmanager.origincloudapis.eu/projects/{project}/regions/{region}/secrets/{secret}/versions/{version}`,
with a number or `latest` as `{version}`; anything else is refused before any
request is made.

At **every start** of the container, restarts included, the supervisor gets an
access token of the instance's service account from the metadata service and
reads each secret of `env` and `files` with `AccessSecretVersion`, over HTTPS from
`secretmanager.origincloudapis.eu` and from no other host, with the server's
certificate checked against the OS's CA certificates. So `latest` picks up a
new version at the next restart. The service account needs to be allowed to
access the versions. If one cannot be read, the container is not started: the
console names the field (`env.DB_PASSWORD`, `files[2].secret`) and what the
API answered, and the start is retried with the restart delays.

The values stay in memory:

- A secret **file** holds the payload byte for byte, on the tmpfs under `/run`,
  with the entry's `mode`, owned by the user and group the container runs as,
  and bound read-only at its `path`.
- A secret **`env` value** replaces a variable of the same name from the image.
  A payload with a NUL byte cannot be one. No payload, and no access token, is
  written to the console or the journal by the supervisor.

### The launcher

containerd saves a container's OCI spec, its environment included, in its
database under `/var/lib/containerd`, on the instance's disk. A secret value is
therefore not put in the spec. A container with a secret `env` value instead
starts through the launcher: the supervisor's own static binary, bound
read-only at `/.origin/launcher`, reads the values from a file on the tmpfs
(`/.origin/env`), sets them in its environment and replaces itself with the
command (`execve`). The command is PID 1, gets the signals and gives its exit
code as without it; a command without a slash is looked up in the container's
`PATH`. It needs no shell and no libc in the image. If the command cannot be
executed, the launcher reports it through `/.origin/status`, and the start
fails like any other. Containers without a secret `env` value start without it.

What the container does with a value is up to it: what it prints goes to the
journal and the serial console like all its output.

## Objects

A `files` entry may name an object in a bucket instead of holding its content,
for configuration kept in object storage:

```json
{ "path": "/etc/app/app.conf",
  "object": { "bucket": "//objectstorage.origincloudapis.eu/projects/{project}/regions/{region}/buckets/{bucket}",
              "key": "app/app.conf" } }
```

At **every start** of the container, restarts included, the supervisor gets
temporary S3 credentials of the instance's service account from the metadata
service and reads each object with a signed `GetObject` over HTTPS from
`objectstorage.{region}.origincloud.zone`, the region being the bucket's,
path-style. So a changed object takes effect at the next restart. The service
account needs to be allowed to read the objects. The key is taken byte for
byte: repeated slashes and `.` or `..` segments are part of it.

- An object is at most **64 MiB**. All files of a container share a tmpfs under
  `/run`, which holds at most half of the instance's memory.
- The file has the entry's `mode`, belongs to the user and group the container
  runs as and is bound read-only at its `path`, as a secret file is.
- If an object cannot be had whole, the container is not started: the console
  names the field (`files[1].object`) and S3's error code, message and request
  id, and the start is retried with the restart delays. The object may be
  written after the instance is launched.
- The supervisor writes no content and no credential to the console, the
  journal or the disk.

**Secrets belong in Secret Manager, not in objects**: use a `secret` file or
`env` value for them (see [Secrets](#secrets)).

## Build and test

You need the Rust toolchain in [`rust-toolchain.toml`](rust-toolchain.toml);
`rustup` installs it on the first `cargo` call, and `protoc` (Debian:
`protobuf-compiler`) must be on the `PATH`: the containerd client compiles
containerd's protobuf files. A build for the static musl target also needs
`musl-gcc` (Debian: `musl-tools`), for the cryptography of the TLS library.

```sh
cargo build --locked --release   # target/release/origin-container-supervisor
cargo test --locked
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
```

CI runs the last three on every pull request and on `main`. It also reads the
runner's journal with `crates/log-shipper/tests/journald.rs`, which is ignored
by default because it needs journald and the right to read it. It also starts a
pinned containerd and runs `tests/containerd.rs` against it, which runs real
containers; the test is ignored by default because it needs root, containerd,
runc and a registry. It is built for musl, since it binds the supervisor's
binary into a container as the launcher, and it searches containerd's root
directory for secret values that must not be there. It also pulls from a private
registry it serves itself, with a certificate for `127.0.0.1` and `localhost`
that must be among the OS's CA certificates:

```sh
sudo ORIGIN_TEST_CONTAINERD_SOCKET=/run/containerd/containerd.sock \
  ORIGIN_TEST_CONTAINERD_ROOT=/var/lib/containerd \
  ORIGIN_TEST_REGISTRY_CERT=registry.crt ORIGIN_TEST_REGISTRY_KEY=registry.key \
  "$(command -v cargo)" test --target x86_64-unknown-linux-musl \
  --test containerd -- --ignored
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
  `containerd.service`, `Restart=on-failure`, a stop timeout of 75 seconds,
  longer than the main container's 30-second grace period, the sidecars' 15
  and the 10 for the logs together). The package does not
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
times and root ownership. The C compiler comes from the release workflow's
runner (`ubuntu-24.04`, `musl-tools`); another version of it may give other
bytes. CI checks it on every pull request
(`release/check-reproducible.sh`), and you can rebuild a release yourself and
compare it with the published `SHA256SUMS`:

```sh
git checkout vX.Y.Z
release/assemble.sh out   # needs protoc, musl-gcc, and the musl target (rustup installs it from rust-toolchain.toml)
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
