//! The domain model of schema versions 1 to 3 of the container OS family.
//!
//! These types are what the rest of the supervisor works with. They are
//! built from the metadata service's JSON by [`super::parse`], which owns
//! the wire form; nothing here knows about JSON.

use std::collections::BTreeMap;
use std::fmt;

/// A reference to a secret version. It names a secret, it is not its value,
/// and it still never reaches a log or the console: `Debug` and `Display`
/// leave it out.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretRef(String);

impl SecretRef {
    pub fn new(reference: impl Into<String>) -> Self {
        SecretRef(reference.into())
    }

    /// The secret version's name below the service,
    /// `projects/{project}/regions/{region}/secrets/{secret}/versions/{version}`,
    /// if the reference is a secret version's full name. Every id is a plain
    /// path segment, so the name can be put in a URL's path as it is.
    pub fn version_path(&self) -> Option<&str> {
        let path = self.0.strip_prefix("//secretmanager.origincloudapis.eu/")?;
        let id = |id: &str| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        };
        let version =
            |v: &str| v == "latest" || (!v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
        match path.split('/').collect::<Vec<_>>()[..] {
            ["projects", p, "regions", r, "secrets", s, "versions", v]
                if id(p) && id(r) && id(s) && version(v) =>
            {
                Some(path)
            }
            _ => None,
        }
    }

    /// The reference, for the one caller that resolves it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretRef(<redacted>)")
    }
}

impl fmt::Display for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// An object in a bucket, `{bucket, key}`: where the content of a file is.
/// Neither is a secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectRef {
    region: String,
    bucket: String,
    key: String,
}

impl ObjectRef {
    /// `None` unless `bucket` is a bucket's full name,
    /// `//objectstorage.origincloudapis.eu/projects/{project}/regions/{region}/buckets/{bucket}`,
    /// and `key` is not empty. The region becomes part of a host name and
    /// the bucket a segment of a path, so both are held to that.
    pub fn new(bucket: &str, key: impl Into<String>) -> Option<Self> {
        let path = bucket.strip_prefix("//objectstorage.origincloudapis.eu/")?;
        let made_of = |id: &str, more: &[u8]| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || more.contains(&b))
        };
        let key = key.into();
        match path.split('/').collect::<Vec<_>>()[..] {
            ["projects", p, "regions", r, "buckets", b]
                if made_of(p, b"-_")
                    && made_of(r, b"-")
                    && made_of(b, b"-_.")
                    && !matches!(b, "." | "..")
                    && !key.is_empty() =>
            {
                Some(ObjectRef {
                    region: r.to_string(),
                    bucket: b.to_string(),
                    key,
                })
            }
            _ => None,
        }
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    /// The bucket's id, not its full name.
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    pub fn key(&self) -> &str {
        &self.key
    }
}

/// `[registry/]repository[:tag][@sha256:digest]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef {
    /// The registry host; `docker.io` for a short name.
    pub registry: String,
    /// The repository path; `library/nginx` for a short `nginx`.
    pub repository: String,
    pub tag: Option<String>,
    /// `sha256:…`.
    pub digest: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartPolicy {
    Always,
    OnFailure,
    Never,
}

impl RestartPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            RestartPolicy::Always => "ALWAYS",
            RestartPolicy::OnFailure => "ON_FAILURE",
            RestartPolicy::Never => "NEVER",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum EnvValue {
    Plain(String),
    Secret(SecretRef),
}

impl fmt::Debug for EnvValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EnvValue::Plain(value) => f.debug_tuple("Plain").field(value).finish(),
            EnvValue::Secret(secret) => f.debug_tuple("Secret").field(secret).finish(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum FileSource {
    Content(String),
    Secret(SecretRef),
    Object(ObjectRef),
}

impl fmt::Debug for FileSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // The content of a file is the customer's; keep it off logs.
            FileSource::Content(content) => write!(f, "Content(<{} bytes>)", content.len()),
            FileSource::Secret(secret) => f.debug_tuple("Secret").field(secret).finish(),
            FileSource::Object(object) => f.debug_tuple("Object").field(object).finish(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    /// Absolute.
    pub path: String,
    /// Permission bits, e.g. `0o444`.
    pub mode: u32,
    pub source: FileSource,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeMount {
    /// The full volume name.
    pub volume: String,
    /// Absolute.
    pub mount_path: String,
    pub read_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct User {
    pub uid: u32,
    pub gid: Option<u32>,
}

/// The container to run, with the schema's defaults applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerConfig {
    pub image: ImageRef,
    /// Replaces the image's `ENTRYPOINT` when present.
    pub command: Option<Vec<String>>,
    /// Replaces the image's `CMD` when present.
    pub args: Option<Vec<String>>,
    pub env: BTreeMap<String, EnvValue>,
    pub files: Vec<File>,
    pub volume_mounts: Vec<VolumeMount>,
    /// The image's when absent.
    pub working_dir: Option<String>,
    /// The image's when absent.
    pub user: Option<User>,
    pub restart_policy: RestartPolicy,
    pub registry_credentials: Option<SecretRef>,
}

/// A container that runs beside the main one. It has neither `volumeMounts` nor
/// `restartPolicy`: its `volume_mounts` are empty and its policy is `ALWAYS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sidecar {
    /// A file name, different from every other sidecar's and not `main`.
    pub name: String,
    pub container: ContainerConfig,
}

/// The log group the instance's logs are shipped to (schema version 3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogGroup {
    name: String,
    region: String,
}

impl LogGroup {
    /// `None` unless `name` is a log group's full name,
    /// `//observability.origincloudapis.eu/projects/{project}/regions/{region}/logGroups/{log_group}`.
    /// The region becomes part of a host name and the name a header's value,
    /// so both are held to that.
    pub fn new(name: &str) -> Option<Self> {
        let path = name.strip_prefix("//observability.origincloudapis.eu/")?;
        let made_of = |id: &str, more: &[u8]| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || more.contains(&b))
        };
        match path.split('/').collect::<Vec<_>>()[..] {
            ["projects", p, "regions", r, "logGroups", g]
                if made_of(p, b"-_") && made_of(r, b"-") && made_of(g, b"-_.") =>
            {
                Some(LogGroup {
                    name: name.to_string(),
                    region: r.to_string(),
                })
            }
            _ => None,
        }
    }

    /// The full name.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn region(&self) -> &str {
        &self.region
    }
}

/// What the metadata service answered, understood.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageConfig {
    pub image_family: String,
    pub container: ContainerConfig,
    /// In the order they start.
    pub sidecars: Vec<Sidecar>,
    /// `logging.log_group`; nothing is shipped without it.
    pub log_group: Option<LogGroup>,
}
