//! The wire form of the metadata service's `image-config` answer, and its
//! explicit parsing into the domain model.
//!
//! The answer is read from a [`serde_json::Value`] field by field instead of
//! through derived deserialization: the errors then name a field (`files[2].mode`)
//! and never repeat a value, so a refusal written to the console cannot leak
//! what the block carried. A field the supervisor does not know is refused:
//! running a container without something the block asked for would be worse
//! than not running it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde_json::{Map, Value};

use super::model::{
    ContainerConfig, EnvValue, File, FileSource, ImageConfig, ImageRef, LogGroup, ObjectRef,
    RestartPolicy, SecretRef, Sidecar, User, VolumeMount,
};

/// The schema versions this supervisor understands: each adds fields to the
/// one before.
const FIRST_SCHEMA_VERSION: u64 = 1;
/// The first with `sidecars`.
const SIDECARS_SCHEMA_VERSION: u64 = 2;
/// The first with `logging`, and the newest.
const LOGGING_SCHEMA_VERSION: u64 = 3;

const DEFAULT_RESTART_POLICY: RestartPolicy = RestartPolicy::Always;
const DEFAULT_FILE_MODE: u32 = 0o444;

const MAX_ARGV: usize = 64;
const MAX_FILES: usize = 32;
const MAX_VOLUME_MOUNTS: usize = 8;
pub const MAX_SIDECARS: usize = 4;
const MAX_NAME_CHARS: usize = 63;
/// The main container's name in the journal; no sidecar may take it.
pub const MAIN_NAME: &str = "main";

/// Why the supervisor does not start anything. Each is written to the
/// console; none of them ends the process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The image family is not `imageFamilies/origin-linux-*-container`.
    NotContainerFamily(String),
    UnknownSchemaVersion(String),
    /// The answer or the block is malformed.
    Invalid {
        field: String,
        reason: &'static str,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::NotContainerFamily(family) => write!(
                f,
                "refusing to start: image family {family:?} is not a container OS family \
                 (imageFamilies/origin-linux-*-container)"
            ),
            Refusal::UnknownSchemaVersion(version) => write!(
                f,
                "refusing to start: schema version {version} is not known to this supervisor \
                 (it knows versions {FIRST_SCHEMA_VERSION} to {LOGGING_SCHEMA_VERSION}); the \
                 image needs a newer supervisor"
            ),
            Refusal::Invalid { field, reason } => {
                write!(
                    f,
                    "refusing to start: invalid image config: {field} {reason}"
                )
            }
        }
    }
}

fn invalid(field: impl Into<String>, reason: &'static str) -> Refusal {
    Refusal::Invalid {
        field: field.into(),
        reason,
    }
}

/// Whether `family` is `…/imageFamilies/origin-linux-<version>-container`.
pub fn is_container_family(family: &str) -> bool {
    let Some(name) = family.rsplit_once("/imageFamilies/").map(|(_, name)| name) else {
        return false;
    };
    name.strip_prefix("origin-linux-")
        .and_then(|rest| rest.strip_suffix("-container"))
        .is_some_and(|version| {
            !version.is_empty()
                && version
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
        })
}

/// Defaults the platform's `schema` carries for fields a block may leave
/// out. They are read from the answer, so a platform that changes a default
/// does not need a new supervisor; the values below are the fallback for an
/// answer whose schema does not say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Defaults {
    restart_policy: RestartPolicy,
    file_mode: u32,
}

impl Defaults {
    fn from_schema(schema: Option<&Value>) -> Result<Defaults, Refusal> {
        let properties = schema.and_then(|schema| schema.pointer("/jsonSchema/properties"));
        let mut defaults = Defaults {
            restart_policy: DEFAULT_RESTART_POLICY,
            file_mode: DEFAULT_FILE_MODE,
        };
        if let Some(value) = properties.and_then(|p| p.pointer("/restartPolicy/default")) {
            defaults.restart_policy = value.as_str().and_then(restart_policy).ok_or_else(|| {
                invalid("schema restartPolicy default", "is not a restart policy")
            })?;
        }
        if let Some(value) =
            properties.and_then(|p| p.pointer("/files/items/properties/mode/default"))
        {
            defaults.file_mode = value
                .as_str()
                .and_then(file_mode)
                .ok_or_else(|| invalid("schema files[].mode default", "is not an octal mode"))?;
        }
        Ok(defaults)
    }
}

/// Parses the body of a `200` answer from `/origin/v1/image-config`.
pub fn parse_image_config(body: &[u8]) -> Result<ImageConfig, Refusal> {
    let answer: Value =
        serde_json::from_slice(body).map_err(|_| invalid("answer", "is not valid JSON"))?;
    let root = Obj::new("answer", &answer)?;

    // The family and the version decide how to read the rest, so they are
    // checked first and alone.
    let family = root.required_str("imageFamily")?;
    if !is_container_family(family) {
        return Err(Refusal::NotContainerFamily(family.to_string()));
    }
    let version = root.required("schemaVersion")?;
    let Some(version @ FIRST_SCHEMA_VERSION..=LOGGING_SCHEMA_VERSION) = version.as_u64() else {
        let shown = match version {
            Value::Number(n) => n.to_string(),
            _ => "(not a number)".to_string(),
        };
        return Err(Refusal::UnknownSchemaVersion(shown));
    };

    let defaults = Defaults::from_schema(root.get("schema"))?;
    let config = root.required("config")?;
    let config = Obj::new("config", config)?;
    let container = parse_container(&config, version, defaults)?;
    let sidecars = parse_sidecars(&config, defaults)?;
    let log_group = parse_logging(&config)?;
    Ok(ImageConfig {
        image_family: family.to_string(),
        container,
        sidecars,
        log_group,
    })
}

/// The `log_group` of `logging`, which [`parse_container`] has accepted as a
/// field of this schema version.
fn parse_logging(config: &Obj) -> Result<Option<LogGroup>, Refusal> {
    let Some(logging) = config.optional_obj("logging")? else {
        return Ok(None);
    };
    logging.only(&["log_group"])?;
    logging
        .optional_str("log_group")?
        .map(|name| {
            LogGroup::new(name).ok_or_else(|| {
                invalid(
                    logging.child("log_group"),
                    "must be a log group's full name",
                )
            })
        })
        .transpose()
}

/// The fields a sidecar has as the main container does.
const SHARED_FIELDS: [&str; 8] = [
    "image",
    "command",
    "args",
    "env",
    "files",
    "workingDir",
    "user",
    "registryCredentials",
];

fn parse_container(
    config: &Obj,
    version: u64,
    defaults: Defaults,
) -> Result<ContainerConfig, Refusal> {
    let mut fields = SHARED_FIELDS.to_vec();
    fields.extend(["volumeMounts", "restartPolicy"]);
    if version >= SIDECARS_SCHEMA_VERSION {
        fields.push("sidecars");
    }
    if version >= LOGGING_SCHEMA_VERSION {
        fields.push("logging");
    }
    config.only(&fields)?;

    let restart_policy = match config.optional_str("restartPolicy")? {
        None => defaults.restart_policy,
        Some(policy) => restart_policy(policy).ok_or_else(|| {
            invalid(
                config.child("restartPolicy"),
                "must be ALWAYS, ON_FAILURE or NEVER",
            )
        })?,
    };
    Ok(ContainerConfig {
        volume_mounts: parse_volume_mounts(config)?,
        restart_policy,
        ..parse_shared(config, defaults)?
    })
}

/// The [`SHARED_FIELDS`] of the main container or of a sidecar, with no
/// volumes and restarted on every exit.
fn parse_shared(config: &Obj, defaults: Defaults) -> Result<ContainerConfig, Refusal> {
    let image = parse_image_ref(config.required_str("image")?)
        .ok_or_else(|| invalid(config.child("image"), "is not a valid image reference"))?;

    let working_dir = config
        .optional_str("workingDir")?
        .map(|dir| absolute(&config.child("workingDir"), dir))
        .transpose()?;
    let user = config
        .optional_str("user")?
        .map(|user| parse_user(&config.child("user"), user))
        .transpose()?;
    let registry_credentials = config
        .optional_str("registryCredentials")?
        .map(|reference| secret_version(&config.child("registryCredentials"), reference))
        .transpose()?;

    Ok(ContainerConfig {
        image,
        command: config.optional_strings("command", MAX_ARGV)?,
        args: config.optional_strings("args", MAX_ARGV)?,
        env: parse_env(config)?,
        files: parse_files(config, defaults)?,
        volume_mounts: Vec::new(),
        working_dir,
        user,
        restart_policy: RestartPolicy::Always,
        registry_credentials,
    })
}

/// The `sidecars`, which [`parse_container`] has accepted as a field of this
/// schema version.
fn parse_sidecars(config: &Obj, defaults: Defaults) -> Result<Vec<Sidecar>, Refusal> {
    let mut fields = SHARED_FIELDS.to_vec();
    fields.push("name");
    let mut names = BTreeSet::new();
    config
        .optional_objs("sidecars", MAX_SIDECARS)?
        .iter()
        .map(|entry| {
            entry.only(&fields)?;
            let field = entry.child("name");
            let name = sidecar_name(&field, entry.required_str("name")?)?;
            if !names.insert(name.clone()) {
                return Err(invalid(field, "is used by another sidecar"));
            }
            Ok(Sidecar {
                name,
                container: parse_shared(entry, defaults)?,
            })
        })
        .collect()
}

/// A sidecar's name is a file name, and a part of journal entries and console
/// lines, which a control character would break.
fn sidecar_name(field: &str, name: &str) -> Result<String, Refusal> {
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || matches!(name, "." | "..")
        || name.chars().any(|c| c == '/' || c.is_control())
    {
        return Err(invalid(
            field,
            "must be a file name of at most 63 characters, without control characters",
        ));
    }
    if name == MAIN_NAME {
        return Err(invalid(field, "is the main container's"));
    }
    Ok(name.to_string())
}

fn parse_env(config: &Obj) -> Result<BTreeMap<String, EnvValue>, Refusal> {
    let Some(env) = config.optional_obj("env")? else {
        return Ok(BTreeMap::new());
    };
    let mut out = BTreeMap::new();
    for (name, value) in env.map {
        if !is_env_name(name) {
            return Err(invalid(
                "env",
                "has a key that is not an environment variable name",
            ));
        }
        let path = env.child(name);
        let value = match value {
            Value::String(plain) => EnvValue::Plain(plain.clone()),
            Value::Object(_) => {
                let secret = Obj::new(&path, value)?;
                secret.only(&["secret"])?;
                EnvValue::Secret(secret_version(
                    &secret.child("secret"),
                    secret.required_str("secret")?,
                )?)
            }
            _ => return Err(invalid(path, "must be a string or {\"secret\": …}")),
        };
        out.insert(name.clone(), value);
    }
    Ok(out)
}

fn parse_files(config: &Obj, defaults: Defaults) -> Result<Vec<File>, Refusal> {
    let items = config.optional_objs("files", MAX_FILES)?;
    let mut seen = BTreeSet::new();
    let mut files = Vec::with_capacity(items.len());
    for file in &items {
        file.only(&["path", "mode", "content", "secret", "object"])?;
        let path = absolute(&file.child("path"), file.required_str("path")?)?;
        if !seen.insert(path.clone()) {
            return Err(invalid(file.child("path"), "is used by another file"));
        }
        let mode = match file.optional_str("mode")? {
            None => defaults.file_mode,
            Some(mode) => file_mode(mode)
                .ok_or_else(|| invalid(file.child("mode"), "must be an octal mode string"))?,
        };
        let source = match (
            file.optional_str("content")?,
            file.optional_str("secret")?,
            file.optional_obj("object")?,
        ) {
            (Some(content), None, None) => FileSource::Content(content.to_string()),
            (None, Some(secret), None) => {
                FileSource::Secret(secret_version(&file.child("secret"), secret)?)
            }
            (None, None, Some(object)) => FileSource::Object(parse_object(&object)?),
            _ => {
                return Err(invalid(
                    file.path.clone(),
                    "needs exactly one of content, secret, object",
                ));
            }
        };
        files.push(File { path, mode, source });
    }
    Ok(files)
}

/// The `object` of a file, `{bucket, key}`.
fn parse_object(object: &Obj) -> Result<ObjectRef, Refusal> {
    object.only(&["bucket", "key"])?;
    let bucket = object.required_str("bucket")?;
    let key = object.required_str("key")?;
    if key.is_empty() {
        return Err(invalid(object.child("key"), "must not be empty"));
    }
    ObjectRef::new(bucket, key).ok_or_else(|| {
        invalid(
            object.child("bucket"),
            "is not a bucket's full name, //objectstorage.origincloudapis.eu/\
             projects/{project}/regions/{region}/buckets/{bucket}",
        )
    })
}

/// A `secret` of `env` or `files`, or `registryCredentials`: nothing but a
/// secret version's full name is ever asked for.
fn secret_version(field: &str, value: &str) -> Result<SecretRef, Refusal> {
    let reference = SecretRef::new(value);
    match reference.version_path() {
        Some(_) => Ok(reference),
        None => Err(invalid(
            field,
            "is not a secret version's full name, //secretmanager.origincloudapis.eu/\
             projects/{project}/regions/{region}/secrets/{secret}/versions/{version}",
        )),
    }
}

fn parse_volume_mounts(config: &Obj) -> Result<Vec<VolumeMount>, Refusal> {
    let items = config.optional_objs("volumeMounts", MAX_VOLUME_MOUNTS)?;
    let mut seen = BTreeSet::new();
    let mut mounts = Vec::with_capacity(items.len());
    for mount in &items {
        mount.only(&["volume", "mountPath", "readOnly"])?;
        let mount_path = absolute(&mount.child("mountPath"), mount.required_str("mountPath")?)?;
        if !seen.insert(mount_path.clone()) {
            return Err(invalid(
                mount.child("mountPath"),
                "is used by another mount",
            ));
        }
        let read_only = match mount.get("readOnly") {
            None => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => return Err(invalid(mount.child("readOnly"), "must be a boolean")),
        };
        mounts.push(VolumeMount {
            volume: mount.required_str("volume")?.to_string(),
            mount_path,
            read_only,
        });
    }
    Ok(mounts)
}

fn restart_policy(value: &str) -> Option<RestartPolicy> {
    match value {
        "ALWAYS" => Some(RestartPolicy::Always),
        "ON_FAILURE" => Some(RestartPolicy::OnFailure),
        "NEVER" => Some(RestartPolicy::Never),
        _ => None,
    }
}

/// An octal permission string such as `0444` or `755`.
fn file_mode(value: &str) -> Option<u32> {
    if value.is_empty() || value.len() > 5 || !value.chars().all(|c| ('0'..='7').contains(&c)) {
        return None;
    }
    u32::from_str_radix(value, 8)
        .ok()
        .filter(|mode| *mode <= 0o7777)
}

fn absolute(field: &str, path: &str) -> Result<String, Refusal> {
    if path.starts_with('/') && !path.contains('\0') {
        Ok(path.to_string())
    } else {
        Err(invalid(field, "must be an absolute path"))
    }
}

fn parse_user(field: &str, value: &str) -> Result<User, Refusal> {
    let bad = || invalid(field, "must be uid[:gid]");
    let (uid, gid) = match value.split_once(':') {
        Some((uid, gid)) => (uid, Some(gid)),
        None => (value, None),
    };
    let number = |s: &str| {
        (!s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
            .then(|| s.parse::<u32>().ok())
            .flatten()
    };
    Ok(User {
        uid: number(uid).ok_or_else(bad)?,
        gid: gid.map(|gid| number(gid).ok_or_else(bad)).transpose()?,
    })
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Parses `[registry/]repository[:tag][@sha256:digest]` as Docker does: the
/// first path component is a registry only when it looks like a host.
pub fn parse_image_ref(value: &str) -> Option<ImageRef> {
    if value.is_empty() || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let (name, digest) = match value.split_once('@') {
        Some((name, digest)) => {
            let hex = digest.strip_prefix("sha256:")?;
            if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            (name, Some(digest.to_string()))
        }
        None => (value, None),
    };
    let (path, tag) = match name.rsplit_once(':') {
        // A colon before the last slash belongs to a registry's port.
        Some((path, tag)) if !tag.contains('/') => {
            let valid = !tag.is_empty()
                && tag.len() <= 128
                && tag
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
            if !valid {
                return None;
            }
            (path, Some(tag.to_string()))
        }
        _ => (name, None),
    };
    let (registry, repository) = match path.split_once('/') {
        Some((first, rest))
            if first.contains('.') || first.contains(':') || first == "localhost" =>
        {
            (first.to_string(), rest.to_string())
        }
        Some(_) => ("docker.io".to_string(), path.to_string()),
        None => ("docker.io".to_string(), format!("library/{path}")),
    };
    let repository_ok = !repository.is_empty()
        && repository.split('/').all(|part| {
            !part.is_empty()
                && part.chars().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
                })
        });
    if !repository_ok || registry.is_empty() {
        return None;
    }
    Some(ImageRef {
        registry,
        repository,
        tag,
        digest,
    })
}

/// A JSON object with the path it was found at, for error messages.
struct Obj<'a> {
    path: String,
    map: &'a Map<String, Value>,
}

impl<'a> Obj<'a> {
    fn new(path: &str, value: &'a Value) -> Result<Self, Refusal> {
        match value {
            Value::Object(map) => Ok(Obj {
                path: path.to_string(),
                map,
            }),
            _ => Err(invalid(path, "must be an object")),
        }
    }

    fn child(&self, key: &str) -> String {
        format!("{}.{key}", self.path)
    }

    /// Refuses a key other than `known`.
    fn only(&self, known: &[&str]) -> Result<(), Refusal> {
        for key in self.map.keys() {
            if !known.contains(&key.as_str()) {
                return Err(Refusal::Invalid {
                    field: self.child(key),
                    reason: "is not a field of this schema version",
                });
            }
        }
        Ok(())
    }

    fn get(&self, key: &str) -> Option<&'a Value> {
        self.map.get(key).filter(|value| !value.is_null())
    }

    fn required(&self, key: &str) -> Result<&'a Value, Refusal> {
        self.get(key)
            .ok_or_else(|| invalid(self.child(key), "is required"))
    }

    fn required_str(&self, key: &str) -> Result<&'a str, Refusal> {
        self.required(key)?
            .as_str()
            .ok_or_else(|| invalid(self.child(key), "must be a string"))
    }

    fn optional_str(&self, key: &str) -> Result<Option<&'a str>, Refusal> {
        self.get(key)
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| invalid(self.child(key), "must be a string"))
            })
            .transpose()
    }

    fn optional_obj(&self, key: &str) -> Result<Option<Obj<'a>>, Refusal> {
        self.get(key)
            .map(|value| Obj::new(&self.child(key), value))
            .transpose()
    }

    fn optional_strings(&self, key: &str, max: usize) -> Result<Option<Vec<String>>, Refusal> {
        let Some(value) = self.get(key) else {
            return Ok(None);
        };
        let items = value
            .as_array()
            .ok_or_else(|| invalid(self.child(key), "must be a list of strings"))?;
        if items.len() > max {
            return Err(invalid(self.child(key), "has too many entries"));
        }
        items
            .iter()
            .map(|item| item.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .map(Some)
            .ok_or_else(|| invalid(self.child(key), "must be a list of strings"))
    }

    fn optional_objs(&self, key: &str, max: usize) -> Result<Vec<Obj<'a>>, Refusal> {
        let Some(value) = self.get(key) else {
            return Ok(Vec::new());
        };
        let items = value
            .as_array()
            .ok_or_else(|| invalid(self.child(key), "must be a list"))?;
        if items.len() > max {
            return Err(invalid(self.child(key), "has too many entries"));
        }
        items
            .iter()
            .enumerate()
            .map(|(i, item)| Obj::new(&format!("{}[{i}]", self.child(key)), item))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FAMILY: &str = "//compute.origincloudapis.eu/imageFamilies/origin-linux-13-container";

    fn answer(config: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "imageFamily": FAMILY,
            "schemaVersion": 1,
            "config": config,
            "schema": { "version": 1, "fields": [], "launchRules": {}, "jsonSchema": {} },
        }))
        .unwrap()
    }

    fn parse(config: Value) -> Result<ImageConfig, Refusal> {
        parse_image_config(&answer(config))
    }

    #[test]
    fn minimal_block_gets_the_defaults() {
        let config = parse(json!({ "image": "docker.io/library/nginx:1.27" })).unwrap();
        assert_eq!(config.image_family, FAMILY);
        let c = config.container;
        assert_eq!(c.image.registry, "docker.io");
        assert_eq!(c.image.repository, "library/nginx");
        assert_eq!(c.image.tag.as_deref(), Some("1.27"));
        assert_eq!(c.restart_policy, RestartPolicy::Always);
        assert!(c.command.is_none() && c.args.is_none() && c.working_dir.is_none());
        assert!(c.env.is_empty() && c.files.is_empty() && c.volume_mounts.is_empty());
    }

    #[test]
    fn full_block() {
        let digest = format!("sha256:{}", "ab".repeat(32));
        let c = parse(json!({
            "image": format!("registry.example.com:5000/team/app@{digest}"),
            "command": ["/bin/app"],
            "args": ["--port", "8080"],
            "env": { "MODE": "prod", "EMPTY": "" },
            "files": [
                { "path": "/etc/app.conf", "content": "x=1" },
                { "path": "/run/script.sh", "mode": "0755", "content": "#!/bin/sh" },
            ],
            "volumeMounts": [
                { "volume": "//pvs.origincloudapis.eu/projects/p/zones/z/volumes/vol-1",
                  "mountPath": "/data" },
                { "volume": "//pvs.origincloudapis.eu/projects/p/zones/z/volumes/vol-2",
                  "mountPath": "/ro", "readOnly": true },
            ],
            "workingDir": "/srv",
            "user": "1000:1001",
            "restartPolicy": "ON_FAILURE",
        }))
        .unwrap()
        .container;
        assert_eq!(c.image.registry, "registry.example.com:5000");
        assert_eq!(c.image.repository, "team/app");
        assert_eq!(c.image.digest.as_deref(), Some(digest.as_str()));
        assert_eq!(c.command, Some(vec!["/bin/app".to_string()]));
        assert_eq!(c.args.as_deref().map(<[String]>::len), Some(2));
        assert_eq!(c.env["MODE"], EnvValue::Plain("prod".into()));
        assert_eq!(c.files[0].mode, 0o444);
        assert_eq!(c.files[1].mode, 0o755);
        assert!(!c.volume_mounts[0].read_only && c.volume_mounts[1].read_only);
        assert_eq!(c.working_dir.as_deref(), Some("/srv"));
        assert_eq!(
            c.user,
            Some(User {
                uid: 1000,
                gid: Some(1001)
            })
        );
        assert_eq!(c.restart_policy, RestartPolicy::OnFailure);
    }

    #[test]
    fn defaults_come_from_the_schema_the_answer_carries() {
        let body = serde_json::to_vec(&json!({
            "imageFamily": FAMILY,
            "schemaVersion": 1,
            "config": { "image": "nginx", "files": [{ "path": "/a", "content": "" }] },
            "schema": { "version": 1, "jsonSchema": { "properties": {
                "restartPolicy": { "default": "NEVER" },
                "files": { "items": { "properties": { "mode": { "default": "0600" } } } },
            } } },
        }))
        .unwrap();
        let c = parse_image_config(&body).unwrap().container;
        assert_eq!(c.restart_policy, RestartPolicy::Never);
        assert_eq!(c.files[0].mode, 0o600);
    }

    #[test]
    fn a_nonsensical_schema_default_is_refused() {
        let body = serde_json::to_vec(&json!({
            "imageFamily": FAMILY, "schemaVersion": 1, "config": { "image": "nginx" },
            "schema": { "jsonSchema": { "properties": { "restartPolicy": { "default": "SOMETIMES" } } } },
        }))
        .unwrap();
        assert!(matches!(
            parse_image_config(&body),
            Err(Refusal::Invalid { .. })
        ));
    }

    #[test]
    fn short_image_names_mean_docker_hub() {
        let r = parse_image_ref("nginx").unwrap();
        assert_eq!(
            (r.registry.as_str(), r.repository.as_str()),
            ("docker.io", "library/nginx")
        );
        let r = parse_image_ref("grafana/grafana:11").unwrap();
        assert_eq!(
            (r.registry.as_str(), r.repository.as_str()),
            ("docker.io", "grafana/grafana")
        );
        let r = parse_image_ref("localhost/app").unwrap();
        assert_eq!(r.registry, "localhost");
        assert!(parse_image_ref("").is_none());
        assert!(parse_image_ref("Nginx").is_none());
        assert!(parse_image_ref("nginx@sha256:abc").is_none());
        assert!(parse_image_ref("nginx:").is_none());
    }

    #[test]
    fn only_container_families_are_accepted() {
        for ok in [
            "//compute.origincloudapis.eu/imageFamilies/origin-linux-13-container",
            "projects/p/imageFamilies/origin-linux-13.1-container",
        ] {
            assert!(is_container_family(ok), "{ok}");
        }
        for bad in [
            "//compute.origincloudapis.eu/imageFamilies/origin-linux-13",
            "//compute.origincloudapis.eu/imageFamilies/origin-linux--container",
            "//compute.origincloudapis.eu/imageFamilies/debian-13-container",
            "origin-linux-13-container",
            "",
        ] {
            assert!(!is_container_family(bad), "{bad}");
        }
    }

    #[test]
    fn a_family_that_is_not_a_container_family_is_refused() {
        let body = serde_json::to_vec(&json!({
            "imageFamily": "//compute.origincloudapis.eu/imageFamilies/origin-linux-13",
            "schemaVersion": 1, "config": { "image": "nginx" },
        }))
        .unwrap();
        let refusal = parse_image_config(&body).unwrap_err();
        assert!(matches!(refusal, Refusal::NotContainerFamily(_)));
        assert!(refusal.to_string().contains("not a container OS family"));
    }

    #[test]
    fn an_unknown_schema_version_is_refused_before_the_config_is_read() {
        let body = serde_json::to_vec(&json!({
            "imageFamily": FAMILY, "schemaVersion": 4, "config": "something new",
        }))
        .unwrap();
        let refusal = parse_image_config(&body).unwrap_err();
        assert_eq!(refusal, Refusal::UnknownSchemaVersion("4".into()));
        assert!(refusal.to_string().contains("version 4"));
        assert!(refusal.to_string().contains("versions 1 to 3"));
    }

    fn parse_version(version: u64, config: Value) -> Result<ImageConfig, Refusal> {
        parse_image_config(
            &serde_json::to_vec(&json!({
                "imageFamily": FAMILY, "schemaVersion": version, "config": config,
            }))
            .unwrap(),
        )
    }

    const LOG_GROUP: &str = "//observability.origincloudapis.eu/projects/p-1/regions/eu-central1/\
                             logGroups/web.prod";

    #[test]
    fn version_3_names_a_log_group() {
        let config = parse_version(
            3,
            json!({ "image": "nginx", "logging": { "log_group": LOG_GROUP } }),
        )
        .unwrap();
        let group = config.log_group.unwrap();
        assert_eq!((group.name(), group.region()), (LOG_GROUP, "eu-central1"));
        for without in [
            json!({ "image": "nginx" }),
            json!({ "image": "nginx", "logging": {} }),
            json!({ "image": "nginx", "logging": null }),
        ] {
            assert_eq!(parse_version(3, without).unwrap().log_group, None);
        }
    }

    #[test]
    fn logging_of_another_shape_or_version_is_refused() {
        let logging = json!({ "log_group": LOG_GROUP });
        let refused = |version, logging: &Value| {
            let config = json!({ "image": "nginx", "logging": logging });
            match parse_version(version, config) {
                Err(Refusal::Invalid { field, .. }) => field,
                other => panic!("{logging}: {other:?}"),
            }
        };
        assert_eq!(refused(1, &logging), "config.logging");
        assert_eq!(refused(2, &logging), "config.logging");
        assert_eq!(refused(3, &json!("x")), "config.logging");
        assert_eq!(
            refused(3, &json!({ "level": "info" })),
            "config.logging.level"
        );
        for name in [
            "web",
            "//observability.example.com/projects/p/regions/r/logGroups/g",
            "//observability.origincloudapis.eu/projects/p/logGroups/g",
            "//observability.origincloudapis.eu/projects/p/regions/r.example.com/logGroups/g",
            "//observability.origincloudapis.eu/projects/p/regions/r/logGroups/",
            "//observability.origincloudapis.eu/projects/p/regions/r/logGroups/g\r\nx: y",
        ] {
            assert_eq!(
                refused(3, &json!({ "log_group": name })),
                "config.logging.log_group"
            );
        }
    }

    fn refused_field(version: u64, config: Value) -> String {
        match parse_version(version, config.clone()) {
            Err(Refusal::Invalid { field, .. }) => field,
            other => panic!("version {version}, {config}: {other:?}"),
        }
    }

    #[test]
    fn each_schema_version_has_its_fields() {
        let sidecars = json!([{ "name": "proxy", "image": "nginx" }]);
        let logging = json!({ "log_group": LOG_GROUP });
        let with_sidecars = json!({ "image": "nginx", "sidecars": sidecars });
        let with_logging = json!({ "image": "nginx", "logging": logging });
        let both = json!({ "image": "nginx", "sidecars": sidecars, "logging": logging });

        assert_eq!(refused_field(1, with_sidecars.clone()), "config.sidecars");
        assert_eq!(refused_field(1, with_logging.clone()), "config.logging");
        assert_eq!(refused_field(2, with_logging), "config.logging");
        assert_eq!(refused_field(2, both.clone()), "config.logging");
        for version in [2, 3] {
            let config = parse_version(version, with_sidecars.clone()).unwrap();
            assert_eq!(config.sidecars.len(), 1);
            assert_eq!(config.log_group, None);
        }
        let config = parse_version(3, both).unwrap();
        assert_eq!(config.sidecars.len(), 1);
        assert!(config.log_group.is_some());
    }

    #[test]
    fn no_sidecars_and_an_empty_list_are_the_same() {
        for config in [
            json!({ "image": "nginx" }),
            json!({ "image": "nginx", "sidecars": [] }),
            json!({ "image": "nginx", "sidecars": null }),
        ] {
            assert_eq!(parse_version(2, config).unwrap().sidecars, []);
        }
    }

    #[test]
    fn a_sidecar_has_the_main_containers_fields_but_no_volumes_and_no_policy() {
        let secret = "//secretmanager.origincloudapis.eu/projects/p/regions/r/secrets/s/versions/1";
        let config = parse_version(
            2,
            json!({ "image": "app", "restartPolicy": "NEVER", "sidecars": [
                { "name": "proxy", "image": "docker.io/library/proxy:3.4",
                  "command": ["/proxy"], "args": ["-v"], "env": { "UPSTREAM": "u" },
                  "files": [{ "path": "/c", "content": "x" }], "user": "5:6",
                  "workingDir": "/srv", "registryCredentials": secret },
                { "name": "second one", "image": "nginx" },
            ] }),
        )
        .unwrap();
        let [proxy, second] = &config.sidecars[..] else {
            panic!("{:?}", config.sidecars);
        };
        assert_eq!(proxy.name, "proxy");
        assert_eq!(proxy.container.image.repository, "library/proxy");
        assert_eq!(proxy.container.command, Some(vec!["/proxy".to_string()]));
        assert_eq!(proxy.container.args, Some(vec!["-v".to_string()]));
        assert_eq!(proxy.container.env.len(), 1);
        assert_eq!(proxy.container.files[0].mode, DEFAULT_FILE_MODE);
        let user = User {
            uid: 5,
            gid: Some(6),
        };
        assert_eq!(proxy.container.user, Some(user));
        assert_eq!(proxy.container.working_dir.as_deref(), Some("/srv"));
        assert!(proxy.container.registry_credentials.is_some());
        assert_eq!(second.name, "second one");
        assert_eq!(second.container.restart_policy, RestartPolicy::Always);
        assert_eq!(config.container.restart_policy, RestartPolicy::Never);
    }

    #[test]
    fn a_sidecar_that_cannot_be_is_refused_with_the_field_named() {
        let with = |key: &str, value: Value| {
            let mut entry = json!({ "name": "a", "image": "nginx" });
            entry[key] = value;
            json!({ "image": "nginx", "sidecars": [entry] })
        };
        for (key, value) in [
            ("volumeMounts", json!([])),
            ("restartPolicy", json!("ALWAYS")),
            ("sidecars", json!([])),
            ("bogus", json!(1)),
            ("name", Value::Null),
            ("name", json!("")),
            ("name", json!(".")),
            ("name", json!("..")),
            ("name", json!("a/b")),
            ("name", json!("a\nb")),
            ("name", json!("main")),
            ("name", json!("n".repeat(64))),
            ("image", Value::Null),
            ("user", json!("root")),
        ] {
            assert_eq!(
                refused_field(2, with(key, value)),
                format!("config.sidecars[0].{key}")
            );
        }
        assert!(parse_version(2, with("name", json!("n".repeat(63)))).is_ok());

        let many = |count: usize| {
            let list: Vec<Value> = (0..count)
                .map(|n| json!({ "name": format!("s{n}"), "image": "nginx" }))
                .collect();
            json!({ "image": "nginx", "sidecars": list })
        };
        assert_eq!(parse_version(2, many(4)).unwrap().sidecars.len(), 4);
        assert_eq!(refused_field(2, many(5)), "config.sidecars");
        let twice = json!({ "name": "a", "image": "nginx" });
        assert_eq!(
            refused_field(2, json!({ "image": "nginx", "sidecars": [twice, twice] })),
            "config.sidecars[1].name"
        );
    }

    #[test]
    fn malformed_answers_are_refused_with_the_field_named() {
        let cases = [
            (json!({}), "config.image"),
            (json!({ "image": 5 }), "config.image"),
            (json!({ "image": "nginx", "bogus": 1 }), "config.bogus"),
            (
                json!({ "image": "nginx", "restartPolicy": "SOMETIMES" }),
                "config.restartPolicy",
            ),
            (
                json!({ "image": "nginx", "workingDir": "srv" }),
                "config.workingDir",
            ),
            (json!({ "image": "nginx", "user": "root" }), "config.user"),
            (json!({ "image": "nginx", "args": ["a", 1] }), "config.args"),
            (
                json!({ "image": "nginx", "args": vec!["a"; 65] }),
                "config.args",
            ),
            (json!({ "image": "nginx", "env": { "1BAD": "x" } }), "env"),
            (
                json!({ "image": "nginx", "env": { "A": 1 } }),
                "config.env.A",
            ),
            (
                json!({ "image": "nginx", "files": [{ "path": "/a", "mode": "0999", "content": "" }] }),
                "config.files[0].mode",
            ),
            (
                json!({ "image": "nginx", "files": [{ "path": "/a" }] }),
                "config.files[0]",
            ),
            (
                json!({ "image": "nginx", "files": [{ "path": "/a", "content": "", "secret": "s" }] }),
                "config.files[0]",
            ),
            (
                json!({ "image": "nginx", "files": [
                    { "path": "/a", "content": "" }, { "path": "/a", "content": "" }] }),
                "config.files[1].path",
            ),
            (
                json!({ "image": "nginx", "volumeMounts": [
                    { "volume": "v", "mountPath": "/d" }, { "volume": "w", "mountPath": "/d" }] }),
                "config.volumeMounts[1].mountPath",
            ),
        ];
        for (config, field) in cases {
            match parse(config.clone()) {
                Err(Refusal::Invalid { field: got, .. }) => {
                    assert!(got.contains(field), "{config}: {got} does not name {field}");
                }
                other => panic!("{config}: {other:?}"),
            }
        }
        assert!(matches!(
            parse_image_config(b"not json"),
            Err(Refusal::Invalid { .. })
        ));
    }

    const SECRET: &str =
        "//secretmanager.origincloudapis.eu/projects/p/regions/r/secrets/hunter2/versions/1";

    #[test]
    fn secrets_are_parsed() {
        let latest = SECRET.replace("versions/1", "versions/latest");
        parse(json!({
            "image": "nginx",
            "env": { "TOKEN": { "secret": SECRET } },
            "files": [{ "path": "/k", "secret": latest }],
        }))
        .unwrap();
    }

    const BUCKET: &str = "//objectstorage.origincloudapis.eu/projects/p-1/regions/eu-central1/\
                          buckets/conf.example";

    fn with_object(object: Value) -> Result<ImageConfig, Refusal> {
        parse(json!({ "image": "nginx", "files": [{ "path": "/k", "object": object }] }))
    }

    #[test]
    fn an_object_is_a_bucket_and_a_key() {
        let key = "a dir//../b+%ü.conf";
        let parsed = with_object(json!({ "bucket": BUCKET, "key": key }))
            .unwrap()
            .container;
        let FileSource::Object(object) = &parsed.files[0].source else {
            panic!("{parsed:?}");
        };
        assert_eq!(
            (object.region(), object.bucket(), object.key()),
            ("eu-central1", "conf.example", key)
        );
    }

    #[test]
    fn an_object_of_another_shape_is_refused_with_the_field_named() {
        const FIELD: &str = "config.files[0].object";
        let mut cases = vec![
            (json!("o"), FIELD.to_string()),
            (json!([BUCKET, "k"]), FIELD.to_string()),
            (json!({ "key": "k" }), format!("{FIELD}.bucket")),
            (json!({ "bucket": BUCKET }), format!("{FIELD}.key")),
            (
                json!({ "bucket": BUCKET, "key": "" }),
                format!("{FIELD}.key"),
            ),
            (
                json!({ "bucket": BUCKET, "key": 1 }),
                format!("{FIELD}.key"),
            ),
            (
                json!({ "bucket": BUCKET, "key": "k", "version": "1" }),
                format!("{FIELD}.version"),
            ),
        ];
        for bucket in [
            "conf",
            "projects/p/regions/r/buckets/b",
            "//objectstorage.example.com/projects/p/regions/r/buckets/b",
            "//objectstorage.origincloudapis.eu/projects/p/buckets/b",
            "//objectstorage.origincloudapis.eu/projects/p/regions/r/buckets/",
            "//objectstorage.origincloudapis.eu/projects/p/regions/r/buckets/..",
            "//objectstorage.origincloudapis.eu/projects/p/regions/r/buckets/b/objects/k",
            "//objectstorage.origincloudapis.eu/projects/p/regions/r.example.com/buckets/b",
            "//objectstorage.origincloudapis.eu/projects/p/regions/r@x/buckets/b",
            "//objectstorage.origincloudapis.eu/projects/p/regions/r/buckets/b?x",
        ] {
            cases.push((
                json!({ "bucket": bucket, "key": "k" }),
                format!("{FIELD}.bucket"),
            ));
        }
        for (object, field) in cases {
            match with_object(object.clone()) {
                Err(Refusal::Invalid { field: got, .. }) => assert_eq!(got, field, "{object}"),
                other => panic!("{object}: {other:?}"),
            }
        }
    }

    #[test]
    fn only_a_secret_versions_full_name_is_a_secret() {
        let bad = [
            "s",
            "projects/p/regions/r/secrets/s/versions/1",
            "//secretmanager.example.com/projects/p/regions/r/secrets/s/versions/1",
            "//secretmanager.origincloudapis.eu/projects/p/secrets/s/versions/1",
            "//secretmanager.origincloudapis.eu/projects/p/regions/r/secrets/s",
            "//secretmanager.origincloudapis.eu/projects/p/regions/r/secrets/s/versions/first",
            "//secretmanager.origincloudapis.eu/projects/p/regions/r/secrets/s/versions/",
            "//secretmanager.origincloudapis.eu/projects/p/regions/r/secrets/../versions/1",
            "//secretmanager.origincloudapis.eu/projects/p/regions/r/secrets/s?x/versions/1",
            "//secretmanager.origincloudapis.eu/projects/p/regions/r/secrets/s/versions/1/x",
        ];
        for reference in bad {
            for (config, field) in [
                (
                    json!({ "image": "nginx", "env": { "T": { "secret": reference } } }),
                    "config.env.T.secret",
                ),
                (
                    json!({ "image": "nginx", "files": [{ "path": "/k", "secret": reference }] }),
                    "config.files[0].secret",
                ),
                (
                    json!({ "image": "nginx", "registryCredentials": reference }),
                    "config.registryCredentials",
                ),
            ] {
                let refusal = parse(config).unwrap_err();
                match &refusal {
                    Refusal::Invalid { field: got, .. } => assert_eq!(got, field, "{reference}"),
                    other => panic!("{reference}: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn debug_and_messages_leave_secret_payloads_out() {
        let secret = SECRET;
        let config = parse(json!({
            "image": "nginx",
            "env": { "TOKEN": { "secret": secret } },
            "files": [{ "path": "/k", "secret": secret }, { "path": "/c", "content": "private text" }],
            "registryCredentials": secret,
        }))
        .unwrap();
        let debug = format!("{config:?} {:#?}", config.container);
        assert!(
            !debug.contains("hunter2") && !debug.contains(secret),
            "{debug}"
        );
        assert!(!debug.contains("private text"), "{debug}");
        assert!(debug.contains("<redacted>"));
        let display = SecretRef::new(secret).to_string();
        assert!(!display.contains("hunter2"));
    }

    #[test]
    fn refusal_messages_do_not_repeat_values() {
        let refusal = parse(json!({ "image": "nginx", "workingDir": "hunter2" })).unwrap_err();
        assert!(!refusal.to_string().contains("hunter2"));
        let refusal =
            parse(json!({ "image": "nginx", "env": { "A": { "secret": 7 } } })).unwrap_err();
        assert!(matches!(refusal, Refusal::Invalid { .. }));
    }
}
