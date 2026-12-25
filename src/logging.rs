//! The logs in a log group: what `logging.log_group` of the block turns on.
//!
//! [`origin_log_shipper`] reads the journal and sends it; this says what of
//! it, where to, and with whose token. The container's output is in the
//! journal already. The supervisor's own messages go to the console only, so
//! from here on they are written to the journal too.

use std::time::Duration;

use origin_log_shipper::{
    Config, HttpsTransport, Identifier, Journalctl, Reporter, Selection, Shipper, TokenSource,
};

use crate::config::model::LogGroup;
use crate::console::Console;
use crate::metadata::http::{HttpTransport, Transport};
use crate::metadata::{TokenError, service_account_token};
use crate::run::output::{JOURNAL_SOCKET, Journal};

/// What journald shows as the program of the container's lines.
pub const CONTAINER_IDENTIFIER: &str = "origin-container";

/// And of the supervisor's own messages.
pub const SUPERVISOR_IDENTIFIER: &str = "origin-container-supervisor";

/// How long sending what is left may take at shutdown.
pub const FLUSH: Duration = Duration::from_secs(10);

/// On a tmpfs, like the journal: a restart of the service goes on where it
/// was, and a reboot, which empties the journal, starts over.
const POSITION_FILE: &str = "/run/origin/logs/position";

const LOG_GROUP_HEADER: &str = "x-origincloud-log-group";

/// syslog's `warning`: it and everything more severe is shipped, of every
/// program.
const WARNING: u8 = 4;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// What is shipped to `group`, and how.
pub fn shipper_config(group: &LogGroup) -> Config {
    // Over journald's socket only: a supervisor without a console writes it,
    // the container's lines included, to its stderr, which would ship them
    // twice.
    let own = |name: &str| Identifier {
        name: name.to_string(),
        transport: Some("journal".to_string()),
    };
    Config {
        url: format!(
            "https://observability.{}.origincloud.zone/v1/logs",
            group.region()
        ),
        headers: vec![(LOG_GROUP_HEADER.to_string(), group.name().to_string())],
        selection: Selection {
            identifiers: vec![own(CONTAINER_IDENTIFIER), own(SUPERVISOR_IDENTIFIER)],
            max_priority: Some(WARNING),
        },
        position_file: POSITION_FILE.into(),
        own_identifier: SUPERVISOR_IDENTIFIER.to_string(),
        interval: Duration::from_secs(5),
        retry_start: Duration::from_secs(1),
        retry_max: Duration::from_secs(300),
    }
}

/// The instance's own access token, asked for at every request.
pub struct InstanceToken<T>(pub T);

impl<T: Transport + Send> TokenSource for InstanceToken<T> {
    fn token(&self) -> Result<String, String> {
        service_account_token(&self.0)
            .map(|token| token.expose().to_string())
            .map_err(|error| match error {
                // Its own message speaks of secrets.
                TokenError::NoServiceAccount => "this instance runs as no service account; \
                     launch it with one that may write to the log group"
                    .to_string(),
                other => other.to_string(),
            })
    }
}

/// What the shipper says goes to the console.
pub struct ToConsole(pub Console);

impl Reporter for ToConsole {
    fn report(&self, message: &str) {
        self.0.supervisor(&format!("logging: {message}"));
    }
}

/// Starts shipping to `group`. `None` without a socket to journald, which is
/// said on the console: the container runs all the same.
pub fn start(group: &LogGroup, console: &Console) -> Option<Shipper> {
    match Journal::new(JOURNAL_SOCKET, SUPERVISOR_IDENTIFIER) {
        Ok(journal) => console.mirror(move |text| journal.send_message(text)),
        Err(error) => {
            console.no_mirror();
            console.supervisor(&format!("cannot make a journald socket: {error}"));
            return None;
        }
    }
    console.supervisor(&format!("shipping logs to {}", group.name()));
    Some(origin_log_shipper::start(
        shipper_config(group),
        Journalctl::default(),
        InstanceToken(HttpTransport::metadata_service()),
        HttpsTransport::new(REQUEST_TIMEOUT),
        ToConsole(console.clone()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_endpoint_is_of_the_log_groups_region() {
        let name = "//observability.origincloudapis.eu/projects/p/regions/eu-central1/logGroups/g";
        let config = shipper_config(&LogGroup::new(name).unwrap());
        assert_eq!(
            config.url,
            "https://observability.eu-central1.origincloud.zone/v1/logs"
        );
        assert_eq!(
            config.headers,
            [("x-origincloud-log-group".to_string(), name.to_string())]
        );
    }
}
