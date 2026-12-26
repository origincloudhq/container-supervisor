//! One `POST` over HTTPS.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ureq::Agent;
use ureq::tls::{Certificate, RootCerts, TlsConfig};

/// Of an answer's body, this much is read.
const MAX_ANSWER: u64 = 64 * 1024;

/// An answer, whatever its status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    /// What `Retry-After` asks for.
    pub retry_after: Option<Duration>,
    pub body: Vec<u8>,
}

/// Sends one request. An error is a request without an answer; its text must
/// not carry a header.
pub trait Transport: Send {
    fn post(&self, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<Reply, String>;
}

/// [`Transport`] over TLS only: no redirect is followed, so the credential
/// only reaches the host it was meant for, and no proxy from the environment
/// is used.
pub struct HttpsTransport {
    agent: Agent,
    no_roots: bool,
}

impl HttpsTransport {
    /// Trusts the CA certificates of the OS. `timeout` covers a whole request.
    pub fn new(timeout: Duration) -> Self {
        let roots = rustls_native_certs::load_native_certs()
            .certs
            .iter()
            .map(|cert| Certificate::from_der(cert.as_ref()).to_owned())
            .collect();
        Self::with_roots(roots, timeout)
    }

    /// Trusts the certificates in `roots`, DER, and nothing else.
    pub fn with_der_roots(roots: &[Vec<u8>], timeout: Duration) -> Self {
        let roots = roots
            .iter()
            .map(|der| Certificate::from_der(der).to_owned())
            .collect();
        Self::with_roots(roots, timeout)
    }

    fn with_roots(roots: Vec<Certificate<'static>>, timeout: Duration) -> Self {
        // `ring` builds statically with a C compiler alone.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let no_roots = roots.is_empty();
        let tls = TlsConfig::builder()
            .root_certs(RootCerts::Specific(Arc::new(roots)))
            .unversioned_rustls_crypto_provider(Arc::new(provider))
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
        HttpsTransport { agent, no_roots }
    }
}

impl Transport for HttpsTransport {
    fn post(&self, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<Reply, String> {
        if self.no_roots {
            return Err("the OS has no CA certificates".into());
        }
        let mut request = self.agent.post(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = request.send(body).map_err(|error| match error {
            // Its message would repeat the URL.
            ureq::Error::BadUri(_) => "the URL is not a valid HTTPS URL".to_string(),
            other => other.to_string(),
        })?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| retry_after(value, SystemTime::now()));
        // The status decides; a body that breaks off only loses its detail.
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_ANSWER)
            .read_to_vec()
            .unwrap_or_default();
        Ok(Reply {
            status,
            retry_after,
            body,
        })
    }
}

/// `Retry-After`: seconds, or an HTTP date (`Sun, 06 Nov 1994 08:49:37 GMT`).
fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let mut parts = value.split_once(", ")?.1.split(' ');
    let day: i64 = parts.next()?.parse().ok()?;
    let name = parts.next()?;
    let month = 1 + [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|month| *month == name)? as i64;
    let year: i64 = parts.next()?.parse().ok()?;
    let mut time = parts
        .next()?
        .split(':')
        .map(|part| part.parse::<i64>().ok());
    let (hour, minute, second) = (time.next()??, time.next()??, time.next()??);
    if !(1970..=9999).contains(&year) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y / 400;
    let yoe = y - era * 400;
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let at = u64::try_from(days * 86_400 + hour * 3_600 + minute * 60 + second).ok()?;
    let now = now.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    Some(Duration::from_secs(at).saturating_sub(now))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_is_seconds_or_a_date() {
        // 1994-11-06T08:49:00Z.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_740);
        let secs = |value| retry_after(value, now).map(|d| d.as_secs());
        assert_eq!(secs("120"), Some(120));
        assert_eq!(secs("Sun, 06 Nov 1994 08:49:37 GMT"), Some(37));
        assert_eq!(secs("Sun, 06 Nov 1994 08:00:00 GMT"), Some(0));
        assert_eq!(secs("soon"), None);
    }
}
