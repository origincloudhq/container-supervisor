//! The sidecars as this machine runs them: images through containerd, output
//! to journald and the serial console.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use super::SidecarRuntime;
use crate::clock::SystemClock;
use crate::config::model::Sidecar;
use crate::console::Console;
use crate::image::containerd::ContainerdPuller;
use crate::image::credentials::BlockCredentials;
use crate::image::record::DigestRecord;
use crate::image::{PinnedImage, ensure_image};
use crate::logging::CONTAINER_IDENTIFIER;
use crate::run::output::{Journal, JournalAndConsole};
use crate::run::stop::{ContainerdTask, Task};
use crate::run::{RunError, RunPaths, Sources, run_one};
use crate::supervise::Shutdown;

pub struct Platform {
    /// The block's, in its order.
    pub sidecars: Vec<Sidecar>,
    /// The main container's; each sidecar has its own beside them.
    pub paths: RunPaths,
    /// Where the digests the sidecars' tags resolved to are recorded.
    pub state_dir: PathBuf,
    pub journal_socket: PathBuf,
    pub sources: Arc<Sources>,
}

impl SidecarRuntime for Platform {
    type Image = PinnedImage;

    fn image(&self, index: usize, console: &Console) -> Result<PinnedImage, RunError> {
        let sidecar = &self.sidecars[index];
        let mut puller = ContainerdPuller::new(&self.paths.socket).map_err(RunError::other)?;
        // By name, which is a file name: the record stays the sidecar's when
        // the list is reordered.
        let state = self.state_dir.join("sidecars").join(&sidecar.name);
        Ok(ensure_image(
            &sidecar.container.image,
            &mut puller,
            &BlockCredentials {
                fetcher: &self.sources.secrets,
                reference: sidecar.container.registry_credentials.as_ref(),
            },
            &DigestRecord::new(state),
            &SystemClock::new(),
            console,
        ))
    }

    fn run(
        &self,
        index: usize,
        image: &PinnedImage,
        stop: &Shutdown,
        console: &Console,
        started: &dyn Fn(),
    ) -> Result<u32, RunError> {
        let sidecar = &self.sidecars[index];
        let paths = self.paths.sidecar(index);
        let journal = Journal::new(&self.journal_socket, CONTAINER_IDENTIFIER)
            .map_err(|error| RunError::new(format!("cannot make a journald socket: {error}")))?
            .of_sidecar(&sidecar.name);
        let sink = Arc::new(JournalAndConsole::new(journal, console.clone()));
        run_one(
            &sidecar.container,
            image,
            &paths,
            sink,
            console,
            stop,
            &self.sources,
            &|| {
                started();
                // Stopped while it was being made, too early for the stop to
                // find its task. On a thread of its own, which has no runtime.
                if stop.requested() {
                    let (socket, id) = (paths.socket.clone(), paths.id.clone());
                    let console = console.clone();
                    thread::spawn(move || {
                        let signalled =
                            ContainerdTask::connect(&socket, &id).and_then(|task| task.terminate());
                        if let Err(error) = signalled {
                            console.supervisor(&format!("cannot stop the container: {error}"));
                        }
                    });
                }
            },
        )
    }

    fn task(&self, index: usize) -> Result<Box<dyn Task>, RunError> {
        let paths = self.paths.sidecar(index);
        Ok(Box::new(ContainerdTask::connect(&paths.socket, &paths.id)?))
    }
}
