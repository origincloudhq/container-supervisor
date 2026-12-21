//! The metadata service client.
//!
//! [`MetadataClient::fetch_image_config`] gets a session token, reads
//! `/origin/v1/image-config` with it and answers the body of the first `200`.
//! It renews the token on `401` and retries everything else, connection
//! errors included, with a bounded backoff and without end: the supervisor
//! has nothing to do until it knows its block, and a `404` or a `503` is
//! normal for a while after boot.
//!
//! What the customer needs to see is written to the console, but only once a
//! condition has lasted, so a slow start does not fill a 115200-baud port.

pub mod http;

use std::fmt;
use std::time::Duration;

use crate::backoff::Backoff;
use crate::clock::Clock;
use crate::console::Console;
use http::{Method, Request, Transport};

const TOKEN_PATH: &str = "/latest/api/token";
const CONFIG_PATH: &str = "/origin/v1/image-config";
const SERVICE_ACCOUNT_TOKEN_PATH: &str = "/latest/meta-data/service-account/token";
/// Answers the service account's id; with that id appended, its temporary
/// S3 credentials.
const SECURITY_CREDENTIALS_PATH: &str = "/latest/meta-data/iam/security-credentials/";
const TOKEN_TTL_HEADER: &str = "X-Origincloud-Metadata-Token-TTL-Seconds";
const TOKEN_HEADER: &str = "X-Origincloud-Metadata-Token";
/// The longest TTL the service grants.
const TOKEN_TTL_SECONDS: u32 = 21_600;

/// How long a missing block (`404`) is normal before it is worth a message.
const NOT_FOUND_GRACE: Duration = Duration::from_secs(5 * 60);
/// How long any other failure lasts before it is written to the console.
const FAILURE_GRACE: Duration = Duration::from_secs(60);

const BACKOFF_START: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// What went wrong with one attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Failure {
    /// No connection, or no complete answer.
    Unreachable,
    /// The service answered something other than `200`.
    Status(u16),
    /// A token or a body that cannot be used.
    BadAnswer,
}

impl Failure {
    fn grace(&self) -> Duration {
        match self {
            Failure::Status(404) => NOT_FOUND_GRACE,
            _ => FAILURE_GRACE,
        }
    }

    fn describe(&self, since: Duration) -> String {
        let minutes = since.as_secs() / 60;
        let how_long = if minutes >= 1 {
            format!("{minutes} min")
        } else {
            format!("{} s", since.as_secs())
        };
        match self {
            Failure::Status(404) => format!(
                "the metadata service has no image config for this instance yet (404 for \
                 {how_long}); is the instance launched with a container block? still trying"
            ),
            Failure::Status(status) => {
                format!("the metadata service answers {status} (for {how_long}); still trying")
            }
            Failure::Unreachable => {
                format!("the metadata service is not reachable (for {how_long}); still trying")
            }
            Failure::BadAnswer => format!(
                "the metadata service sent an answer that cannot be used (for {how_long}); \
                 still trying"
            ),
        }
    }
}

/// A run of the same failure, and whether the console heard of it.
struct Streak {
    failure: Failure,
    since: Duration,
    reported: bool,
}

pub struct MetadataClient<'a, T, C> {
    transport: T,
    clock: C,
    console: &'a Console,
    token: Option<String>,
}

impl<'a, T: Transport, C: Clock> MetadataClient<'a, T, C> {
    pub fn new(transport: T, clock: C, console: &'a Console) -> Self {
        MetadataClient {
            transport,
            clock,
            console,
            token: None,
        }
    }

    /// Reads the image config, retrying until the service answers `200`.
    /// Returns the answer's body; [`crate::config::parse_image_config`]
    /// reads it.
    pub fn fetch_image_config(&mut self) -> Vec<u8> {
        let mut backoff = Backoff::new(BACKOFF_START, BACKOFF_MAX);
        let mut streak: Option<Streak> = None;
        loop {
            match self.attempt() {
                Ok(body) => {
                    if streak.as_ref().is_some_and(|s| s.reported) {
                        self.console
                            .supervisor("the metadata service answers again");
                    }
                    return body;
                }
                // The token expired or was never valid: get a new one. A
                // token that has just been issued and is refused is a
                // failure like any other, so it cannot spin.
                Err(Attempt::TokenRefused { fresh: false }) => {
                    self.token = None;
                    continue;
                }
                Err(Attempt::TokenRefused { fresh: true }) => {
                    self.token = None;
                    self.note(&mut streak, Failure::Status(401));
                }
                Err(Attempt::Failed(failure)) => self.note(&mut streak, failure),
            }
            self.clock.sleep(backoff.next_delay());
        }
    }

    /// One pass: token if there is none, then the config.
    fn attempt(&mut self) -> Result<Vec<u8>, Attempt> {
        let fresh = self.token.is_none();
        if fresh {
            self.token = Some(self.new_token()?);
        }
        let token = self.token.clone().unwrap_or_default();
        let request = Request {
            method: Method::Get,
            path: CONFIG_PATH.into(),
            headers: vec![(TOKEN_HEADER, token)],
        };
        match self.transport.send(&request) {
            Ok(response) if response.status == 200 => Ok(response.body),
            Ok(response) if response.status == 401 => Err(Attempt::TokenRefused { fresh }),
            Ok(response) => Err(Attempt::Failed(Failure::Status(response.status))),
            Err(_) => Err(Attempt::Failed(Failure::Unreachable)),
        }
    }

    fn new_token(&self) -> Result<String, Attempt> {
        session_token(&self.transport).map_err(Attempt::Failed)
    }

    /// Records a failure and, once it has lasted past its grace period,
    /// tells the console, once per run of the same failure.
    fn note(&self, streak: &mut Option<Streak>, failure: Failure) {
        let now = self.clock.now();
        match streak {
            Some(s) if s.failure == failure => {}
            _ => {
                *streak = Some(Streak {
                    failure,
                    since: now,
                    reported: false,
                })
            }
        }
        if let Some(s) = streak {
            let lasted = now.saturating_sub(s.since);
            if !s.reported && lasted >= s.failure.grace() {
                s.reported = true;
                self.console.supervisor(&s.failure.describe(lasted));
            }
        }
    }
}

/// A new session token.
fn session_token<T: Transport + ?Sized>(transport: &T) -> Result<String, Failure> {
    let request = Request {
        method: Method::Put,
        path: TOKEN_PATH.into(),
        headers: vec![(TOKEN_TTL_HEADER, TOKEN_TTL_SECONDS.to_string())],
    };
    let response = transport.send(&request).map_err(|_| Failure::Unreachable)?;
    if response.status != 200 {
        return Err(Failure::Status(response.status));
    }
    String::from_utf8(response.body)
        .map(|body| body.trim().to_string())
        .ok()
        .filter(|token| !token.is_empty() && !token.contains(['\r', '\n']))
        .ok_or(Failure::BadAnswer)
}

/// The access token of the service account the instance runs as. `Debug`
/// does not print it, and it has no `Display`.
pub struct AccessToken(String);

impl AccessToken {
    /// The token, for the `Authorization` header of a request.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessToken(<redacted>)")
    }
}

/// Why there is no access token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenError {
    /// The instance runs as no service account.
    NoServiceAccount,
    Unreachable,
    Status(u16),
    BadAnswer,
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenError::NoServiceAccount => f.write_str(
                "this instance runs as no service account, so it cannot read secrets; \
                 launch it with one that may",
            ),
            TokenError::Unreachable => f.write_str("the metadata service is not reachable"),
            TokenError::Status(status) => write!(
                f,
                "the metadata service answers {status} for the service account token"
            ),
            TokenError::BadAnswer => {
                f.write_str("the metadata service sent a service account token that cannot be used")
            }
        }
    }
}

impl From<Failure> for TokenError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Unreachable => TokenError::Unreachable,
            Failure::Status(status) => TokenError::Status(status),
            Failure::BadAnswer => TokenError::BadAnswer,
        }
    }
}

/// A `GET` with a session token. A `401` is answered with a new session
/// token, once.
fn get_with_session<T: Transport + ?Sized>(
    transport: &T,
    path: &str,
) -> Result<http::Response, Failure> {
    let mut renewed = false;
    loop {
        let request = Request {
            method: Method::Get,
            path: path.to_string().into(),
            headers: vec![(TOKEN_HEADER, session_token(transport)?)],
        };
        let response = transport.send(&request).map_err(|_| Failure::Unreachable)?;
        if response.status != 401 || renewed {
            return Ok(response);
        }
        renewed = true;
    }
}

/// The service account's current access token. It lives for minutes, so it
/// is asked for when it is needed and not kept.
pub fn service_account_token<T: Transport + ?Sized>(
    transport: &T,
) -> Result<AccessToken, TokenError> {
    let response = get_with_session(transport, SERVICE_ACCOUNT_TOKEN_PATH)?;
    match response.status {
        200 => serde_json::from_slice::<serde_json::Value>(&response.body)
            .ok()
            .and_then(|answer| answer["access_token"].as_str().map(str::to_string))
            .filter(|token| !token.is_empty() && !token.chars().any(char::is_control))
            .map(AccessToken)
            .ok_or(TokenError::BadAnswer),
        404 => Err(TokenError::NoServiceAccount),
        status => Err(TokenError::Status(status)),
    }
}

/// Temporary S3 credentials of the service account the instance runs as.
/// `Debug` does not print them.
pub struct S3Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: String,
}

impl fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("S3Credentials(<redacted>)")
    }
}

/// Why there are no S3 credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialsError {
    /// The instance runs as no service account.
    NoServiceAccount,
    Unreachable,
    Status(u16),
    BadAnswer,
}

impl fmt::Display for CredentialsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CredentialsError::NoServiceAccount => f.write_str(
                "this instance runs as no service account, so it cannot read objects; \
                 launch it with one that may",
            ),
            CredentialsError::Unreachable => f.write_str("the metadata service is not reachable"),
            CredentialsError::Status(status) => write!(
                f,
                "the metadata service answers {status} for the S3 credentials"
            ),
            CredentialsError::BadAnswer => {
                f.write_str("the metadata service sent S3 credentials that cannot be used")
            }
        }
    }
}

impl From<Failure> for CredentialsError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Unreachable => CredentialsError::Unreachable,
            Failure::Status(404) => CredentialsError::NoServiceAccount,
            Failure::Status(status) => CredentialsError::Status(status),
            Failure::BadAnswer => CredentialsError::BadAnswer,
        }
    }
}

/// The service account's temporary S3 credentials. They expire, so they are
/// asked for at every start of the container and not kept.
pub fn s3_credentials<T: Transport + ?Sized>(
    transport: &T,
) -> Result<S3Credentials, CredentialsError> {
    let read = |path: &str| -> Result<Vec<u8>, CredentialsError> {
        let response = get_with_session(transport, path)?;
        match response.status {
            200 => Ok(response.body),
            status => Err(Failure::Status(status).into()),
        }
    };
    let id = String::from_utf8(read(SECURITY_CREDENTIALS_PATH)?)
        .map_err(|_| CredentialsError::BadAnswer)?;
    // It goes into the next request's path.
    let id = id.trim();
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.');
    if id.is_empty() || matches!(id, "." | "..") || !id.bytes().all(plain) {
        return Err(CredentialsError::BadAnswer);
    }
    let answer: serde_json::Value =
        serde_json::from_slice(&read(&format!("{SECURITY_CREDENTIALS_PATH}{id}"))?)
            .map_err(|_| CredentialsError::BadAnswer)?;
    let field = |name: &str| {
        answer[name]
            .as_str()
            .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic()))
            .map(str::to_string)
            .ok_or(CredentialsError::BadAnswer)
    };
    Ok(S3Credentials {
        access_key_id: field("AccessKeyId")?,
        secret_access_key: field("SecretAccessKey")?,
        session_token: field("Token")?,
    })
}

enum Attempt {
    /// `401` for the token in use; `fresh` when it was issued for this attempt.
    TokenRefused {
        fresh: bool,
    },
    Failed(Failure),
}

#[cfg(test)]
mod tests;
