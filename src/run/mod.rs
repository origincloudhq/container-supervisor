//! Running a container, the instance's main one or a sidecar: started afresh
//! through containerd, its output sent to journald and the serial console.
//!
//! [`run_container`] does one start, from the image in the content store to
//! the container's exit:
//!
//! 1. removes the container, task and snapshot of an earlier start, so the
//!    container's file system is made from the image every time and only the
//!    volumes keep data (`docker run --rm`);
//! 2. reads the image's config, and puts a snapshot on top of its layers
//!    (before all of this, the block's secrets and objects are fetched:
//!    without one of them there is no start);
//! 3. works out the user, the command, the environment and the mounts, and
//!    writes them as an OCI spec ([`spec`]);
//! 4. creates the container and its task and starts it, reading its output
//!    from FIFOs ([`output`]);
//! 5. waits for it to exit and answers the exit code.
//!
//! What an exit means, and the stop when the OS shuts down, are the
//! business of [`crate::supervise`].

pub mod containerd;
pub mod files;
pub mod host;
pub mod image_config;
pub mod output;
pub mod seccomp;
pub mod spec;
pub mod stop;
pub mod user;

use std::env::consts;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread;
use std::time::Duration;

use crate::clock::SystemClock;
use crate::config::model::ContainerConfig;
use crate::console::Console;
use crate::image::PinnedImage;
use crate::launch;
use crate::objects::{self, ObjectFetcher};
use crate::secrets::{self, SecretFetcher, Secrets};
use crate::supervise::Shutdown;
use crate::volumes;
use containerd::Containerd;
use output::{LineSink, Reader, Stream, open_fifo};
use spec::{Bind, SpecInput, build_spec, merge_env, process_args};
use user::{resolve_user, user_spec};

/// The main container's id, its snapshot's key.
pub const CONTAINER_ID: &str = "origin-container";

/// The id of the sidecar at `index` of the block's list. Not its name, which
/// containerd may not take as an id.
pub fn sidecar_id(index: usize) -> String {
    format!("origin-sidecar-{index}")
}

#[derive(Debug)]
pub struct RunError(String);

impl RunError {
    pub fn new(message: impl Into<String>) -> Self {
        RunError(message.into())
    }

    pub fn other(error: impl fmt::Display) -> Self {
        RunError(error.to_string())
    }
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RunError {}

impl From<image_config::ImageError> for RunError {
    fn from(error: image_config::ImageError) -> Self {
        RunError(error.to_string())
    }
}

/// What a run of one container has for its own: its id and where it keeps its
/// files on the host. All of those are under `/run`: none of them survives a
/// reboot, none of them may.
#[derive(Clone, Debug)]
pub struct RunPaths {
    /// The container's id in containerd.
    pub id: String,
    /// containerd's socket.
    pub socket: PathBuf,
    /// The tmpfs for the block's inline files.
    pub files: PathBuf,
    /// The FIFOs of the container's output.
    pub io: PathBuf,
    /// Where a snapshot is mounted to read the image's passwd and group.
    pub probe: PathBuf,
    /// Where the volumes are mounted.
    pub volumes: PathBuf,
    /// `/etc/resolv.conf` and `/etc/hosts`, which the container gets from the host.
    pub host_etc: PathBuf,
    /// The supervisor's static binary, the launcher of a container with
    /// secret `env` values.
    pub launcher: PathBuf,
}

impl Default for RunPaths {
    fn default() -> Self {
        RunPaths {
            id: CONTAINER_ID.to_string(),
            socket: crate::image::containerd::SOCKET.into(),
            files: "/run/origin/files".into(),
            io: "/run/origin/io".into(),
            probe: "/run/origin/probe".into(),
            volumes: volumes::MOUNT_DIR.into(),
            host_etc: "/etc".into(),
            launcher: std::env::current_exe()
                .unwrap_or_else(|_| "/usr/bin/origin-container-supervisor".into()),
        }
    }
}

impl RunPaths {
    /// The paths of the sidecar at `index`, beside these, the main
    /// container's: what containers write or mount is each one's own.
    pub fn sidecar(&self, index: usize) -> RunPaths {
        let dir = self
            .files
            .parent()
            .unwrap_or(Path::new("/run/origin"))
            .join("sidecars")
            .join(index.to_string());
        RunPaths {
            id: sidecar_id(index),
            files: dir.join("files"),
            io: dir.join("io"),
            probe: dir.join("probe"),
            ..self.clone()
        }
    }
}

/// Removes what earlier runs of the supervisor left of the containers `ids`,
/// whether or not the block still has them.
pub fn remove_leftovers(socket: &Path, ids: &[String], console: &Console) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let Ok(runtime) = runtime else { return };
    runtime.block_on(async {
        // Without containerd the start that follows says why.
        let Ok(containerd) = Containerd::connect(socket).await else {
            return;
        };
        for id in ids {
            if let Err(error) = containerd.remove_previous(id).await {
                console.supervisor(&format!("cannot remove what was left of {id}: {error}"));
            }
        }
    });
}

/// The binds of the volumes, `resolv.conf` and `hosts`.
fn host_binds(config: &ContainerConfig, paths: &RunPaths) -> Result<Vec<Bind>, RunError> {
    let mut binds = Vec::new();
    for mount in &config.volume_mounts {
        let id = volumes::volume_id(&mount.volume).map_err(RunError::other)?;
        binds.push(Bind {
            source: paths.volumes.join(id).to_string_lossy().into_owned(),
            destination: mount.mount_path.clone(),
            read_only: mount.read_only,
        });
    }
    for name in ["resolv.conf", "hosts"] {
        let source = paths.host_etc.join(name);
        if source.exists() {
            binds.push(Bind {
                source: source.to_string_lossy().into_owned(),
                destination: format!("/etc/{name}"),
                read_only: true,
            });
        }
    }
    Ok(binds)
}

/// Where what a block only names comes from: secret values and objects.
pub struct Sources {
    pub secrets: SecretFetcher,
    pub objects: ObjectFetcher,
}

impl Sources {
    /// The platform's services, with the instance's credentials.
    pub fn platform() -> Self {
        Sources {
            secrets: SecretFetcher::platform(),
            objects: ObjectFetcher::platform(),
        }
    }
}

/// One start of the main container, up to its exit. Answers the exit code.
pub fn run_container(
    config: &ContainerConfig,
    image: &PinnedImage,
    paths: &RunPaths,
    sink: Arc<dyn LineSink>,
    console: &Console,
    shutdown: &Shutdown,
    sources: &Arc<Sources>,
) -> Result<u32, RunError> {
    let started = || {
        if shutdown.requested() {
            // The OS began shutting down while the container was being made,
            // too early for the thread that got the signal to find its task:
            // stop it from here, on a thread of its own.
            let (socket, console) = (paths.socket.clone(), console.clone());
            thread::spawn(move || {
                stop::stop_container(&socket, &SystemClock::new(), &console);
            });
        }
    };
    run_one(
        config, image, paths, sink, console, shutdown, sources, &started,
    )
}

/// [`run_container`] for any container: `started` is called once its process
/// runs.
#[allow(clippy::too_many_arguments)]
pub fn run_one(
    config: &ContainerConfig,
    image: &PinnedImage,
    paths: &RunPaths,
    sink: Arc<dyn LineSink>,
    console: &Console,
    shutdown: &Shutdown,
    sources: &Arc<Sources>,
    started: &dyn Fn(),
) -> Result<u32, RunError> {
    let secrets = fetch(config, paths, sources, shutdown)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(RunError::other)?;
    runtime.block_on(run(config, image, paths, sink, console, &secrets, started))
}

/// The block's secrets, and its objects put on the tmpfs, on a thread of
/// their own, so that the OS shutting down does not have to wait for a
/// service that does not answer.
fn fetch(
    config: &ContainerConfig,
    paths: &RunPaths,
    sources: &Arc<Sources>,
    shutdown: &Shutdown,
) -> Result<Secrets, RunError> {
    if !secrets::names_secrets(config) && !objects::names_objects(&config.files) {
        return Ok(Secrets::default());
    }
    let (sender, fetched) = channel();
    let (config, dir, sources) = (config.clone(), paths.files.clone(), sources.clone());
    thread::spawn(move || {
        // Nobody listens after a shutdown.
        let _ = sender.send(fetch_all(&config, &dir, &sources));
    });
    loop {
        if shutdown.requested() {
            return Err(RunError::new(
                "the OS is shutting down; secrets and objects are not waited for",
            ));
        }
        match fetched.recv_timeout(Duration::from_millis(100)) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(RunError::new("fetching secrets and objects failed"));
            }
        }
    }
}

/// The secrets first: they are small, and without them nothing need be
/// downloaded.
fn fetch_all(config: &ContainerConfig, dir: &Path, sources: &Sources) -> Result<Secrets, RunError> {
    let secrets = sources.secrets.fetch(config).map_err(RunError::other)?;
    if objects::names_objects(&config.files) {
        files::make_tmpfs(dir)
            .map_err(|error| RunError::new(format!("cannot make the files' tmpfs: {error}")))?;
        sources
            .objects
            .fetch(&config.files, dir)
            .map_err(RunError::other)?;
    }
    Ok(secrets)
}

async fn run(
    config: &ContainerConfig,
    image: &PinnedImage,
    paths: &RunPaths,
    sink: Arc<dyn LineSink>,
    console: &Console,
    secrets: &Secrets,
    started: &dyn Fn(),
) -> Result<u32, RunError> {
    let containerd = Containerd::connect(&paths.socket).await?;

    console.supervisor("removing what an earlier start of the container left");
    containerd.remove_previous(&paths.id).await?;

    let name = image.pinned.to_string();
    let settings = containerd.image_settings(&name).await?;
    let parent = image_config::chain_id(&settings.diff_ids)
        .ok_or_else(|| RunError::new(format!("image {name} has no layers")))?;
    let mounts = containerd.prepare_snapshot(&paths.id, &parent).await?;

    let (passwd, group) = host::read_user_database(&mounts, &paths.probe)
        .map_err(|error| RunError::new(format!("cannot read the image's users: {error}")))?;
    let user = resolve_user(
        &user_spec(config.user, &settings.user),
        passwd.as_deref(),
        group.as_deref(),
    )
    .map_err(RunError::other)?;

    let hostname = host::hostname();
    let home = user.home.clone().unwrap_or_else(|| "/".to_string());
    let working_dir = config
        .working_dir
        .clone()
        .filter(|dir| !dir.is_empty())
        .or_else(|| Some(settings.working_dir.clone()).filter(|dir| !dir.is_empty()))
        .unwrap_or_else(|| "/".to_string());
    let mut args =
        process_args(config, &settings.entrypoint, &settings.cmd).map_err(RunError::other)?;
    let env = merge_env(&settings.env, &config.env, &hostname, &home);
    let launched = !secrets.env.is_empty();
    if launched {
        args = launch::wrap(args);
    }

    let mut binds = host_binds(config, paths)?;
    binds.extend(
        files::prepare(&paths.files, &config.files, secrets, &user, &paths.launcher).map_err(
            |error| {
                RunError::new(format!(
                    "cannot write the block's files: {}",
                    objects::cannot_write(&error)
                ))
            },
        )?,
    );

    let spec = build_spec(SpecInput {
        args,
        env,
        cwd: working_dir,
        user: &user,
        hostname: &hostname,
        arch: consts::ARCH,
        binds,
    })
    .map_err(RunError::other)?;

    let (stdout_path, stderr_path) = (paths.io.join("stdout"), paths.io.join("stderr"));
    let readers = open_readers(&paths.io, &stdout_path, &stderr_path, &sink)?;

    containerd.create_container(&paths.id, &name, &spec).await?;
    console.supervisor(&format!("starting the container from {name}"));
    let exit = match containerd
        .start_task(&paths.id, mounts, &stdout_path, &stderr_path)
        .await
    {
        Ok(()) => {
            started();
            containerd.wait_and_delete_task(&paths.id).await
        }
        Err(error) => Err(error),
    };
    // The task is gone: what is left in the FIFOs is all the output there is.
    for reader in readers {
        reader.finish();
    }
    let code = exit?;
    if launched && let Some(failure) = files::launcher_failure(&paths.files) {
        return Err(RunError::new(failure));
    }
    console.supervisor(&format!("the container exited with code {code}"));
    Ok(code)
}

fn open_readers(
    dir: &Path,
    stdout: &Path,
    stderr: &Path,
    sink: &Arc<dyn LineSink>,
) -> Result<Vec<Reader>, RunError> {
    let failed = |error: std::io::Error| {
        RunError::new(format!("cannot make the container's output pipes: {error}"))
    };
    // Old pipes, with whatever an earlier container left in them, go.
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).map_err(failed)?;
    Ok(vec![
        Reader::start(
            open_fifo(stdout).map_err(failed)?,
            Stream::Stdout,
            sink.clone(),
        ),
        Reader::start(
            open_fifo(stderr).map_err(failed)?,
            Stream::Stderr,
            sink.clone(),
        ),
    ])
}

#[cfg(test)]
mod tests;
