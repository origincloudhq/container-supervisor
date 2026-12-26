//! `origin-container-supervisor`: runs the one container of an Origin Cloud
//! container OS instance.

use std::fs::OpenOptions;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

use origin_container_supervisor::clock::SystemClock;
use origin_container_supervisor::config::parse_image_config;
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
use origin_container_supervisor::run::{RunPaths, Sources, run_container};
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
    watch_for_term(
        shutdown.clone(),
        console.clone(),
        pump.clone(),
        shipper.clone(),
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
            let mut puller = match ContainerdPuller::new(SOCKET) {
                Ok(puller) => puller,
                Err(error) => {
                    console.supervisor(&format!("cannot start the image puller: {error}"));
                    park(&console)
                }
            };
            let sources = Arc::new(Sources::platform());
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
            let journal = match Journal::new(JOURNAL_SOCKET, logging::CONTAINER_IDENTIFIER) {
                Ok(journal) => journal,
                Err(error) => {
                    console.supervisor(&format!("cannot make a journald socket: {error}"));
                    park(&console)
                }
            };
            let sink = Arc::new(JournalAndConsole::new(journal, console.clone()));
            let paths = RunPaths::default();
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
                &SystemPowerOff,
                &console,
            );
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

/// The OS shutting down: `SIGTERM` stops the container, with a grace period,
/// and the supervisor ends after it. Without a container there is nothing to
/// wait for and the supervisor ends at once.
fn watch_for_term(
    shutdown: Arc<Shutdown>,
    console: Console,
    pump: Pump,
    shipper: Arc<OnceLock<Shipper>>,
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
                console.supervisor("the OS is shutting down; no container is running");
                flush(&shipper);
                console.close();
                join_pump(&pump);
                std::process::exit(0);
            }
            Found::Already => {}
        }
    });
}
