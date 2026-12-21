//! `origin-container-supervisor`: runs the one container of an Origin Cloud
//! container OS instance.

use std::fs::OpenOptions;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;

use origin_container_supervisor::clock::SystemClock;
use origin_container_supervisor::config::{ImageConfig, Refusal, parse_image_config};
use origin_container_supervisor::console::Console;
use origin_container_supervisor::image::containerd::{ContainerdPuller, SOCKET};
use origin_container_supervisor::image::ensure_image;
use origin_container_supervisor::image::record::{DigestRecord, STATE_DIR};
use origin_container_supervisor::metadata::MetadataClient;
use origin_container_supervisor::metadata::http::HttpTransport;
use origin_container_supervisor::run::output::{JOURNAL_SOCKET, Journal, JournalAndConsole};
use origin_container_supervisor::run::{RunPaths, run_container};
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
            match run_container(
                &config.container,
                &image,
                &RunPaths::default(),
                sink,
                &console,
            ) {
                Ok(code) => {
                    // What the container said last must reach the port before
                    // the process ends. The supervision part decides what an
                    // exit means; until then the service ends with the code.
                    console.close();
                    let _ = pump.join();
                    ExitCode::from(u8::try_from(code).unwrap_or(u8::MAX))
                }
                Err(error) => {
                    console.supervisor(&format!("cannot run the container: {error}"));
                    park(&console)
                }
            }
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
