//! `origin-container-supervisor`: runs the one container of an Origin Cloud
//! container OS instance.

use std::fs::OpenOptions;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use origin_container_supervisor::clock::SystemClock;
use origin_container_supervisor::config::{ImageConfig, Refusal, parse_image_config};
use origin_container_supervisor::console::Console;
use origin_container_supervisor::image::containerd::{ContainerdPuller, SOCKET};
use origin_container_supervisor::image::ensure_image;
use origin_container_supervisor::image::record::{DigestRecord, STATE_DIR};
use origin_container_supervisor::launch;
use origin_container_supervisor::metadata::MetadataClient;
use origin_container_supervisor::metadata::http::HttpTransport;
use origin_container_supervisor::run::output::{JOURNAL_SOCKET, Journal, JournalAndConsole};
use origin_container_supervisor::run::stop::stop_container;
use origin_container_supervisor::run::{RunPaths, run_container};
use origin_container_supervisor::secrets::SecretFetcher;
use origin_container_supervisor::supervise::{Found, Shutdown, SystemPowerOff, signal, supervise};
use origin_container_supervisor::volumes::{self, SystemHost};

const USAGE: &str = "Usage: origin-container-supervisor [--version]";

/// The serial console.
const CONSOLE_DEVICE: &str = "/dev/ttyS0";

/// What journald shows as the program of the container's lines.
const JOURNAL_IDENTIFIER: &str = "origin-container";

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
    watch_for_term(shutdown.clone(), console.clone(), pump.clone());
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

    match load(&body) {
        Ok(config) => {
            console.supervisor(&format!(
                "image config for {}: image {}/{}, restart policy {}",
                config.image_family,
                config.container.image.registry,
                config.container.image.repository,
                config.container.restart_policy.as_str(),
            ));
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
            // Does not return before the image is in the content store.
            let image = ensure_image(
                &config.container.image,
                &mut puller,
                &DigestRecord::new(STATE_DIR),
                &clock,
                &console,
            );
            let journal = match Journal::new(JOURNAL_SOCKET, JOURNAL_IDENTIFIER) {
                Ok(journal) => journal,
                Err(error) => {
                    console.supervisor(&format!("cannot make a journald socket: {error}"));
                    park(&console)
                }
            };
            let sink = Arc::new(JournalAndConsole::new(journal, console.clone()));
            let paths = RunPaths::default();
            let secrets = Arc::new(SecretFetcher::platform());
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
                        &secrets,
                    )
                },
                &clock,
                &*shutdown,
                &SystemPowerOff,
                &console,
            );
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

fn load(body: &[u8]) -> Result<ImageConfig, Refusal> {
    let config = parse_image_config(body)?;
    if let Some(field) = config.container.first_unsupported_field() {
        return Err(Refusal::Unsupported { field });
    }
    Ok(config)
}

/// Waits for the service to be stopped.
fn park(console: &Console) -> ! {
    loop {
        thread::park();
        let _ = console;
    }
}

type Pump = Arc<Mutex<Option<JoinHandle<()>>>>;

fn join_pump(pump: &Pump) {
    let handle = pump
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(handle) = handle {
        let _ = handle.join();
    }
}

/// The OS shutting down: `SIGTERM` stops the container, with a grace period,
/// and the supervisor ends after it. Without a container there is nothing to
/// wait for and the supervisor ends at once.
fn watch_for_term(shutdown: Arc<Shutdown>, console: Console, pump: Pump) {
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
                console.close();
                join_pump(&pump);
                std::process::exit(0);
            }
            Found::Already => {}
        }
    });
}
