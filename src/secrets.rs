//! The block's secrets: the secret `env` values and `files`, and the
//! registry's credentials, fetched with the credentials of the instance's
//! service account.
//!
//! Every start of the container asks the metadata service for an access
//! token and Secret Manager for each reference again, so `latest` picks up a
//! new version at the next restart. Nothing is cached, and nothing is written
//! here: a payload stays in memory until it is put on a tmpfs.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

use crate::config::model::{ContainerConfig, EnvValue, FileSource, SecretRef};
use crate::https::{Https, HttpsClient};
use crate::metadata::http::{HttpTransport, Transport};
use crate::metadata::{AccessToken, service_account_token};

/// The one host secrets are read from.
const SECRET_MANAGER: &str = "https://secretmanager.origincloudapis.eu";
/// The largest payload a secret version has.
const MAX_PAYLOAD: usize = 64 * 1024;
/// Room for that payload in base64, with what comes around it.
const MAX_ANSWER: u64 = 256 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// How much of a string the API sent is written to the console.
const MAX_SHOWN: usize = 300;

/// A secret's value. `Debug` does not print it, and it has no `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct Payload(Vec<u8>);

impl Payload {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Payload(bytes.into())
    }

    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Payload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Payload(<redacted>)")
    }
}

/// The values of one start of the container.
#[derive(Debug, Default)]
pub struct Secrets {
    /// The secret `env` values, by variable name.
    pub env: Vec<(String, Payload)>,
    /// The secret `files`, by their index in the block's `files`.
    pub files: Vec<(usize, Payload)>,
}

/// Why a secret could not be had. It names the field of the block and what
/// the service said, never a payload or a token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchError {
    field: String,
    reason: String,
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: cannot fetch the secret: {}",
            self.field, self.reason
        )
    }
}

impl std::error::Error for FetchError {}

/// Whether the block names any secret this fetches.
pub fn names_secrets(config: &ContainerConfig) -> bool {
    config
        .env
        .values()
        .any(|value| matches!(value, EnvValue::Secret(_)))
        || config
            .files
            .iter()
            .any(|file| matches!(file.source, FileSource::Secret(_)))
}

/// Where secrets come from: the metadata service for the token, Secret
/// Manager for the values.
pub struct SecretFetcher {
    metadata: Box<dyn Transport + Send + Sync>,
    https: Arc<dyn Https>,
}

impl SecretFetcher {
    pub fn new(metadata: Box<dyn Transport + Send + Sync>, https: Arc<dyn Https>) -> Self {
        SecretFetcher { metadata, https }
    }

    /// The instance's metadata service and the platform's Secret Manager.
    pub fn platform() -> Self {
        Self::new(
            Box::new(HttpTransport::metadata_service()),
            Arc::new(HttpsClient::new(REQUEST_TIMEOUT)),
        )
    }

    /// The values of every secret the block names. The first that cannot be
    /// had ends it.
    pub fn fetch(&self, config: &ContainerConfig) -> Result<Secrets, FetchError> {
        let mut secrets = Secrets::default();
        let mut token = None;
        for (name, value) in &config.env {
            let EnvValue::Secret(reference) = value else {
                continue;
            };
            let field = format!("env.{name}");
            let payload = self.access(&field, reference, &mut token)?;
            if payload.expose().contains(&0) {
                return Err(FetchError {
                    field,
                    reason: "the payload has a NUL byte, which an environment variable \
                             cannot hold"
                        .to_string(),
                });
            }
            secrets.env.push((name.clone(), payload));
        }
        for (index, file) in config.files.iter().enumerate() {
            let FileSource::Secret(reference) = &file.source else {
                continue;
            };
            let field = format!("files[{index}].secret");
            let payload = self.access(&field, reference, &mut token)?;
            secrets.files.push((index, payload));
        }
        Ok(secrets)
    }

    /// The value of one secret, with a token of its own. `field` is what an
    /// error names.
    pub fn fetch_one(&self, field: &str, reference: &SecretRef) -> Result<Payload, FetchError> {
        self.access(field, reference, &mut None)
    }

    /// `AccessSecretVersion`, with the token of this start: it is asked for
    /// at the first reference.
    fn access(
        &self,
        field: &str,
        reference: &SecretRef,
        token: &mut Option<AccessToken>,
    ) -> Result<Payload, FetchError> {
        let failed = |reason: String| FetchError {
            field: field.to_string(),
            reason,
        };
        let path = reference
            .version_path()
            .ok_or_else(|| failed("it is not a secret version's full name".to_string()))?;
        let token = match token {
            Some(token) => token,
            None => token.insert(
                service_account_token(self.metadata.as_ref())
                    .map_err(|error| failed(error.to_string()))?,
            ),
        };
        let response = self
            .https
            .get(
                &format!("{SECRET_MANAGER}/v1beta1/{path}:access"),
                &[("Authorization", &format!("Bearer {}", token.expose()))],
                MAX_ANSWER,
            )
            .map_err(|error| failed(format!("no answer from Secret Manager: {error}")))?;
        if response.status != 200 {
            return Err(failed(api_error(response.status, &response.body, token)));
        }
        // Nothing of the answer goes into a message: it may hold the payload.
        payload(&response.body)
            .ok_or_else(|| failed("Secret Manager sent an answer that cannot be used".to_string()))
    }
}

fn payload(body: &[u8]) -> Option<Payload> {
    let answer: Value = serde_json::from_slice(body).ok()?;
    // An empty payload's `data` is left out.
    let data = match answer.get("payload")?.as_object()?.get("data") {
        None => Vec::new(),
        Some(data) => STANDARD.decode(data.as_str()?).ok()?,
    };
    (data.len() <= MAX_PAYLOAD).then_some(Payload(data))
}

/// The API's reason, message and request id, out of its error body.
fn api_error(status: u16, body: &[u8], token: &AccessToken) -> String {
    let answer: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let error = &answer["error"];
    let detail = |key: &str| {
        error["details"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|detail| detail[key].as_str())
    };
    let shown = |text: &str| -> String {
        text.replace(token.expose(), "<redacted>")
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(MAX_SHOWN)
            .collect()
    };
    let mut out = format!("Secret Manager answers {status}");
    if let Some(reason) = detail("reason").or_else(|| error["status"].as_str()) {
        out.push(' ');
        out.push_str(&shown(reason));
    }
    if let Some(message) = error["message"].as_str() {
        out.push_str(": ");
        out.push_str(&shown(message));
    }
    if let Some(id) = detail("requestId") {
        out.push_str(&format!(" (request id {})", shown(id)));
    }
    out
}

#[cfg(test)]
mod tests;
