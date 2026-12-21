//! The HTTPS client for the platform's APIs.
//!
//! One `GET` at a time, over TLS only, with the server's certificate checked
//! against the CA certificates of the OS. A redirect is never followed, so a
//! token only ever reaches the host it was meant for. Every request has a
//! deadline that covers all of it, and reads no more than the caller allows.
//! No proxy from the environment is used.

use std::fmt;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::Duration;

use ureq::Agent;
use ureq::tls::{Certificate, RootCerts, TlsConfig};

use crate::metadata::http::Response;

/// What went wrong with a request that got no answer. It never carries the
/// URL, a header or anything the server sent as a body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpsError(String);

impl HttpsError {
    pub fn new(message: impl Into<String>) -> Self {
        HttpsError(message.into())
    }
}

impl fmt::Display for HttpsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HttpsError {}

fn describe(error: ureq::Error) -> HttpsError {
    match error {
        // Its message would repeat the URL.
        ureq::Error::BadUri(_) => HttpsError::new("the URL is not a valid HTTPS URL"),
        ureq::Error::RequireHttpsOnly(_) => HttpsError::new("only HTTPS is allowed"),
        ureq::Error::BodyExceedsLimit(limit) => {
            HttpsError::new(format!("the answer is larger than {limit} bytes"))
        }
        other => HttpsError::new(other.to_string()),
    }
}

/// Why a download did not give its whole body.
#[derive(Debug)]
pub enum DownloadError {
    /// No answer, or an answer that ended early.
    Https(HttpsError),
    /// The body is larger than the caller allows.
    TooLarge,
    /// The body could not be written where the caller wants it.
    Write(io::Error),
}

/// How much of the body of an answer that is not `200` a download reads.
const MAX_ERROR_BODY: u64 = 64 * 1024;

/// `ring`, rather than rustls's default, which needs more than a C compiler to
/// build statically. rustls marks it deprecated for having no post-quantum key
/// exchange; TLS 1.3 with a classical one is what it offers.
#[allow(deprecated)]
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Sends one `GET` and reads its answer, whatever its status.
pub trait Https: Send + Sync {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        max_body: u64,
    ) -> Result<Response, HttpsError>;
}

/// Sends one `GET` whose answer may be too large to hold in memory.
pub trait Download: Send + Sync {
    /// Writes the body of a `200` to `out`, at most `max_body` bytes of it,
    /// and leaves the answer's body empty; the body of another status is
    /// answered and not written. An answer that ends before its end is an
    /// error.
    fn download(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        out: &mut dyn Write,
        max_body: u64,
    ) -> Result<Response, DownloadError>;
}

pub struct HttpsClient {
    agent: Agent,
    /// No CA certificate to check a server against.
    no_roots: bool,
}

impl HttpsClient {
    /// A client that trusts the CA certificates of the OS.
    pub fn new(timeout: Duration) -> Self {
        let roots = rustls_native_certs::load_native_certs()
            .certs
            .iter()
            .map(|cert| Certificate::from_der(cert.as_ref()).to_owned())
            .collect();
        Self::with_roots(roots, timeout)
    }

    /// A client that trusts `roots` and nothing else.
    pub fn with_roots(roots: Vec<Certificate<'static>>, timeout: Duration) -> Self {
        let no_roots = roots.is_empty();
        let tls = TlsConfig::builder()
            .root_certs(RootCerts::Specific(Arc::new(roots)))
            .unversioned_rustls_crypto_provider(Arc::new(crypto_provider()))
            .build();
        let agent = Agent::config_builder()
            .tls_config(tls)
            .https_only(true)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .http_status_as_error(false)
            .timeout_global(Some(timeout))
            .proxy(None)
            .build()
            .new_agent();
        HttpsClient { agent, no_roots }
    }
}

impl HttpsClient {
    /// Sends the request and reads the head of the answer.
    fn call(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<ureq::http::Response<ureq::Body>, HttpsError> {
        if self.no_roots {
            return Err(HttpsError::new("the OS has no CA certificates"));
        }
        let mut request = self.agent.get(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.call().map_err(describe)
    }
}

impl Https for HttpsClient {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        max_body: u64,
    ) -> Result<Response, HttpsError> {
        let mut response = self.call(url, headers)?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .with_config()
            .limit(max_body)
            .read_to_vec()
            .map_err(describe)?;
        Ok(Response { status, body })
    }
}

impl Download for HttpsClient {
    fn download(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        out: &mut dyn Write,
        max_body: u64,
    ) -> Result<Response, DownloadError> {
        let broken = |message: String| DownloadError::Https(HttpsError::new(message));
        let response = self.call(url, headers).map_err(DownloadError::Https)?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
        };
        let length = header("content-length").and_then(|value| value.parse::<u64>().ok());
        let chunked = header("transfer-encoding")
            .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
        let mut body = response.into_body().into_reader();
        if status != 200 {
            let mut said = Vec::new();
            // What arrived of it is enough to report.
            let _ = body.take(MAX_ERROR_BODY).read_to_end(&mut said);
            return Ok(Response { status, body: said });
        }
        if length.is_some_and(|length| length > max_body) {
            return Err(DownloadError::TooLarge);
        }
        // A body that ends where the connection does cannot be told from one
        // that was cut off.
        if length.is_none() && !chunked {
            return Err(broken("the answer does not say where it ends".to_string()));
        }
        let mut buffer = vec![0u8; 64 * 1024];
        let mut received = 0u64;
        loop {
            let n = match body.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(broken(format!("the download broke off: {error}"))),
            };
            received += n as u64;
            if received > max_body {
                return Err(DownloadError::TooLarge);
            }
            out.write_all(&buffer[..n]).map_err(DownloadError::Write)?;
        }
        if !chunked && length.is_some_and(|length| length != received) {
            return Err(broken("the download ended early".to_string()));
        }
        Ok(Response {
            status,
            body: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests;
