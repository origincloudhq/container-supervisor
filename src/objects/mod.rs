//! The block's `object` files, fetched from their buckets with the temporary
//! S3 credentials of the instance's service account.
//!
//! Every start of the container asks the metadata service for credentials
//! and S3 for each object again, so a changed object takes effect at the
//! next restart. Nothing is cached. An object is streamed into a file of the
//! directory given, the tmpfs, and is never held in memory whole.

pub mod sigv4;

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::config::model::{File, FileSource, ObjectRef};
use crate::https::{Download, DownloadError, HttpsClient};
use crate::metadata::http::{HttpTransport, Transport};
use crate::metadata::{S3Credentials, s3_credentials};
use sigv4::{Scope, amz_date, authorization, encode_key, sha256_hex};

/// The largest object a file can be.
pub const MAX_OBJECT: u64 = 64 * 1024 * 1024;
/// The deadline of one object's download.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// How much of a string S3 sent is written to the console.
const MAX_SHOWN: usize = 300;

/// Why an object could not be had. It names the field of the block and what
/// the service said, never content or a credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchError {
    field: String,
    reason: String,
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: cannot fetch the object: {}",
            self.field, self.reason
        )
    }
}

impl std::error::Error for FetchError {}

/// Whether the block names any object.
pub fn names_objects(files: &[File]) -> bool {
    files
        .iter()
        .any(|file| matches!(file.source, FileSource::Object(_)))
}

/// Where the file of `files[index]` is put in `dir`.
pub fn file_path(dir: &Path, index: usize) -> PathBuf {
    dir.join(format!("file-{index}"))
}

/// Where objects come from: the metadata service for the credentials, S3 for
/// the content.
pub struct ObjectFetcher {
    metadata: Box<dyn Transport + Send + Sync>,
    s3: Arc<dyn Download>,
}

impl ObjectFetcher {
    pub fn new(metadata: Box<dyn Transport + Send + Sync>, s3: Arc<dyn Download>) -> Self {
        ObjectFetcher { metadata, s3 }
    }

    /// The instance's metadata service and the platform's object storage.
    pub fn platform() -> Self {
        Self::new(
            Box::new(HttpTransport::metadata_service()),
            Arc::new(HttpsClient::new(DOWNLOAD_TIMEOUT)),
        )
    }

    /// Downloads every object of `files` into `dir`, each to its
    /// [`file_path`], readable by root alone. The first that cannot be had
    /// ends it and leaves no part of itself behind.
    pub fn fetch(&self, files: &[File], dir: &Path) -> Result<(), FetchError> {
        let mut credentials = None;
        for (index, file) in files.iter().enumerate() {
            let FileSource::Object(object) = &file.source else {
                continue;
            };
            let failed = |reason: String| FetchError {
                field: format!("files[{index}].object"),
                reason,
            };
            let credentials = match &mut credentials {
                Some(credentials) => credentials,
                none => none.insert(
                    s3_credentials(self.metadata.as_ref())
                        .map_err(|error| failed(error.to_string()))?,
                ),
            };
            let path = file_path(dir, index);
            self.download(object, credentials, &path)
                .map_err(|reason| {
                    let _ = fs::remove_file(&path);
                    failed(reason)
                })?;
        }
        Ok(())
    }

    /// One signed `GetObject`, into a new file at `path`.
    fn download(
        &self,
        object: &ObjectRef,
        credentials: &S3Credentials,
        path: &Path,
    ) -> Result<(), String> {
        let host = format!("objectstorage.{}.origincloud.zone", object.region());
        let resource = format!("/{}/{}", object.bucket(), encode_key(object.key()));
        let date = amz_date(SystemTime::now());
        let empty = sha256_hex(b"");
        let signed = [
            ("host", host.as_str()),
            ("x-amz-content-sha256", empty.as_str()),
            ("x-amz-date", date.as_str()),
            ("x-amz-security-token", credentials.session_token.as_str()),
        ];
        let scope = Scope {
            access_key_id: &credentials.access_key_id,
            secret_access_key: &credentials.secret_access_key,
            region: object.region(),
            service: "s3",
            date: &date,
        };
        let authorization = authorization(&scope, "GET", &resource, &signed, &empty);
        let mut headers = signed.to_vec();
        headers.push(("authorization", &authorization));

        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| cannot_write(&error))?;
        let response = self
            .s3
            .download(
                &format!("https://{host}{resource}"),
                &headers,
                &mut out,
                MAX_OBJECT,
            )
            .map_err(|error| match error {
                DownloadError::Https(error) => format!("no complete answer from S3: {error}"),
                DownloadError::TooLarge => format!(
                    "the object is larger than {} MiB, the most a file can be",
                    MAX_OBJECT / (1024 * 1024)
                ),
                DownloadError::Write(error) => cannot_write(&error),
            })?;
        if response.status != 200 {
            return Err(s3_error(response.status, &response.body, credentials));
        }
        Ok(())
    }
}

/// Why a file could not be written to the tmpfs; a full one is said to be.
pub fn cannot_write(error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::StorageFull {
        "the tmpfs under /run is too small for all the files: it holds at most half of the \
         instance's memory; use smaller files or an instance type with more memory"
            .to_string()
    } else {
        format!("cannot write to the tmpfs: {error}")
    }
}

/// The text of the first `<name>` element of an S3 error.
fn element(body: &str, name: &str) -> Option<String> {
    let start = body.split_once(&format!("<{name}>"))?.1;
    let text = start.split_once(&format!("</{name}>"))?.0;
    Some(
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

/// S3's code, message and request id, out of its error body, and nothing
/// else of it.
fn s3_error(status: u16, body: &[u8], credentials: &S3Credentials) -> String {
    let body = String::from_utf8_lossy(body);
    let shown = |name: &str| -> Option<String> {
        let mut text = element(&body, name)?;
        for secret in [
            &credentials.access_key_id,
            &credentials.secret_access_key,
            &credentials.session_token,
        ] {
            text = text.replace(secret.as_str(), "<redacted>");
        }
        Some(
            text.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .take(MAX_SHOWN)
                .collect(),
        )
    };
    let mut out = format!("S3 answers {status}");
    if let Some(code) = shown("Code") {
        out.push(' ');
        out.push_str(&code);
    }
    if let Some(message) = shown("Message") {
        out.push_str(": ");
        out.push_str(&message);
    }
    if let Some(id) = shown("RequestId") {
        out.push_str(&format!(" (request id {id})"));
    }
    out
}

#[cfg(test)]
mod tests;
