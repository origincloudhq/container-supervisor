//! `origin-container-supervisor`: runs the container of an Origin Cloud
//! container OS instance, and its sidecars.

use std::fs::OpenOptions;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

use origin_container_supervisor::clock::SystemClock;
use origin_container_supervisor::config::{MAX_SIDECARS, parse_image_config};
use origin_container_supervisor::console::Console;
use origin_container_supervisor::image::containerd::{ContainerdPuller, SOCKET};
use origin_container_supervisor::image::credentials::BlockCredentials;
use origin_container_supervisor::image::ensure_image;
use origin_container_supervisor::image::record::{DigestRecord, STATE_DIR};
use origin_container_supervisor::launch;
use origin_container_supervisor::logging::{self, FLUSH};
use origin_container_supervisor::metadata::MetadataClient;
use origin_container_supervisor::metadata::http::HttpTransport;
use origin_container_supervisor::run::output::{JOURNAL_SOCKET, Journal, JournalAndConsole};
use origin_container_supervisor::run::stop::stop_container;
use origin_container_supervisor::run::{
    RunPaths, Sources, remove_leftovers, run_container, sidecar_id,
};
use origin_container_supervisor::sidecars::platform::Platform;
use origin_container_supervisor::sidecars::{GRACE, PowerOffAfter, Sidecars};
use origin_container_supervisor::supervise::{Found, Shutdown, SystemPowerOff, signal, supervise};
use origin_container_supervisor::volumes::{self, SystemHost};
use origin_log_shipper::Shipper;

const USAGE: &str = "Usage: origin-container-supervisor [--version]";

/// The serial console.
const CONSOLE_DEVICE: &str = "/dev/ttyS0";

/// Bytes of container output the console buffers before it drops and marks
/// the gap. At 115200 baud the port moves about 11 KiB a second.
const CONSOLE_BUFFER: usize = 64 * 1024;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1).peekable();
    // Inside the container: nothing of the daemon may run before the command.
    if args.next_if(|arg| arg == launch::FLAG).is_some() {
        return launch::run(args.collect());
    }
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => {
            println!("origin-container-supervisor {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown argument: {other}\n{USAGE}");
            ExitCode::from(2)
        }
        None => run(),
    }
}

fn run() -> ExitCode {
    // Before any thread exists, so that none of them takes the signal.
    if let Err(error) = signal::block_term() {
        eprintln!("cannot block SIGTERM: {error}");
    }
    let console = Console::new(CONSOLE_BUFFER);
    let writer = console.clone();
    let pump = match OpenOptions::new().write(true).open(CONSOLE_DEVICE) {
        Ok(mut port) => thread::spawn(move || writer.pump(&mut port)),
        Err(error) => {
            // Without a console the messages still reach journald.
            eprintln!("cannot open {CONSOLE_DEVICE}: {error}");
            thread::spawn(move || writer.pump(&mut std::io::stderr()))
        }
    };
    let pump = Arc::new(Mutex::new(Some(pump)));
    let shutdown = Arc::new(Shutdown::new());
    let shipper = Arc::new(OnceLock::new());
    let sidecars = Arc::new(OnceLock::new());
    watch_for_term(
        shutdown.clone(),
        console.clone(),
        pump.clone(),
        shipper.clone(),
        sidecars.clone(),
    );
    console.supervisor(&format!(
        "origin-container-supervisor {} starting",
        env!("CARGO_PKG_VERSION")
    ));

    let body = MetadataClient::new(
        HttpTransport::metadata_service(),
        SystemClock::new(),
        &console,
    )
    .fetch_image_config();

    match parse_image_config(&body) {
        Ok(config) => {
            console.supervisor(&format!(
                "image config for {}: image {}/{}, restart policy {}",
                config.image_family,
                config.container.image.registry,
                config.container.image.repository,
                config.container.restart_policy.as_str(),
            ));
            for sidecar in &config.sidecars {
                console.supervisor(&format!(
                    "image config: sidecar {}: image {}/{}",
                    sidecar.name,
                    sidecar.container.image.registry,
                    sidecar.container.image.repository,
                ));
            }
            // Before anything that can fail, so that the log group hears why.
            match &config.log_group {
                Some(group) => {
                    if let Some(started) = logging::start(group, &console) {
                        let _ = shipper.set(started);
                    }
                }
                None => console.no_mirror(),
            }
            let clock = SystemClock::new();
            if let Err(error) = volumes::prepare(
                &config.container.volume_mounts,
                &SystemHost,
                &clock,
                &console,
            ) {
                console.supervisor(&error.to_string());
                // The container must not start without its volumes, and
                // exiting would only restart the service into the same state.
                park(&console)
            }
            let journal = match Journal::new(JOURNAL_SOCKET, logging::CONTAINER_IDENTIFIER) {
                Ok(journal) => journal,
                Err(error) => {
                    console.supervisor(&format!("cannot make a journald socket: {error}"));
                    park(&console)
                }
            };
            let sink = Arc::new(JournalAndConsole::new(journal, console.clone()));
            let paths = RunPaths::default();
            let sources = Arc::new(Sources::platform());

            // A supervisor that died left its containers running, and the
            // block may have had more sidecars then.
            let mut left: Vec<String> = (0..MAX_SIDECARS).map(sidecar_id).collect();
            if !config.sidecars.is_empty() {
                left.push(paths.id.clone());
            }
            remove_leftovers(&paths.socket, &left, &console);
            let names = config.sidecars.iter().map(|s| s.name.clone()).collect();
            let platform = Platform {
                sidecars: config.sidecars.clone(),
                paths: paths.clone(),
                state_dir: STATE_DIR.into(),
                journal_socket: JOURNAL_SOCKET.into(),
                sources: sources.clone(),
            };
            let sidecars =
                sidecars.get_or_init(|| Sidecars::new(platform, names, GRACE, console.clone()));

            // `false` when the OS shuts down before the last one runs.
            if sidecars.start(&shutdown) {
                let mut puller = match ContainerdPuller::new(SOCKET) {
                    Ok(puller) => puller,
                    Err(error) => {
                        console.supervisor(&format!("cannot start the image puller: {error}"));
                        park(&console)
                    }
                };
                // Does not return before the image is in the content store.
                let image = ensure_image(
                    &config.container.image,
                    &mut puller,
                    &BlockCredentials {
                        fetcher: &sources.secrets,
                        reference: config.container.registry_credentials.as_ref(),
                    },
                    &DigestRecord::new(STATE_DIR),
                    &clock,
                    &console,
                );
                supervise(
                    config.container.restart_policy,
                    || {
                        run_container(
                            &config.container,
                            &image,
                            &paths,
                            sink.clone(),
                            &console,
                            &shutdown,
                            &sources,
                        )
                    },
                    &clock,
                    &*shutdown,
                    &PowerOffAfter(sidecars, SystemPowerOff),
                    &console,
                );
            }
            sidecars.stop();
            flush(&shipper);
            // What was said last must reach the port before the process ends.
            console.close();
            join_pump(&pump);
            ExitCode::SUCCESS
        }
        Err(refusal) => {
            console.supervisor(&refusal.to_string());
            // Exiting would only restart the service into the same refusal.
            park(&console)
        }
    }
}

/// Waits for the service to be stopped.
fn park(console: &Console) -> ! {
    loop {
        thread::park();
        let _ = console;
    }
}

/// Sends the rest of the logs, if any are shipped.
fn flush(shipper: &OnceLock<Shipper>) {
    if let Some(shipper) = shipper.get() {
        shipper.finish(FLUSH);
    }
}

type Pump = Arc<Mutex<Option<JoinHandle<()>>>>;

fn join_pump(pump: &Pump) {
    // Held while joining: a second caller, about to end the process, waits
    // too.
    let mut slot = pump.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(handle) = slot.take() {
        let _ = handle.join();
    }
}

/// The OS shutting down: `SIGTERM` stops the main container, with a grace
/// period, then the sidecars, and the supervisor ends after them. Without a
/// main container the sidecars are stopped at once, and without any container
/// there is nothing to wait for.
fn watch_for_term(
    shutdown: Arc<Shutdown>,
    console: Console,
    pump: Pump,
    shipper: Arc<OnceLock<Shipper>>,
    sidecars: Arc<OnceLock<Sidecars<Platform>>>,
) {
    thread::spawn(move || {
        if let Err(error) = signal::wait_for_term() {
            console.supervisor(&format!("cannot wait for SIGTERM: {error}"));
            return;
        }
        match shutdown.request() {
            Found::Running => stop_container(
                RunPaths::default().socket.as_path(),
                &SystemClock::new(),
                &console,
            ),
            Found::Idle => {
                if !sidecars.get().is_some_and(Sidecars::stop) {
                    console.supervisor("the OS is shutting down; no container is running");
                }
                flush(&shipper);
                console.close();
                join_pump(&pump);
                std::process::exit(0);
            }
            Found::Already => {}
        }
    });
}
