//! What the supervisor needs from an image in the content store: the
//! manifest of the host's platform, and from its config the defaults
//! (`ENTRYPOINT`, `CMD`, `ENV`, working directory, user) and the layers'
//! diff IDs, which name the snapshot the container's file system starts from.

use std::fmt;

use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug, PartialEq, Eq)]
pub struct ImageError(String);

impl ImageError {
    pub fn new(message: impl Into<String>) -> Self {
        ImageError(message.into())
    }
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ImageError {}

/// What an image's top-level document is.
#[derive(Debug, PartialEq, Eq)]
pub enum Document {
    /// A manifest list or OCI index: the digest of the manifest for the host.
    Index { manifest: String },
    /// A manifest: the digest of its config.
    Manifest { config: String },
}

/// Reads an image's top-level document, choosing from an index the manifest
/// for `os`/`architecture`.
pub fn parse_document(bytes: &[u8], os: &str, architecture: &str) -> Result<Document, ImageError> {
    let doc: Value = serde_json::from_slice(bytes)
        .map_err(|error| ImageError::new(format!("the image's manifest is not JSON: {error}")))?;
    if let Some(manifests) = doc.get("manifests").and_then(Value::as_array) {
        let found = manifests.iter().find(|entry| {
            entry["platform"]["os"] == os && entry["platform"]["architecture"] == architecture
        });
        return found
            .and_then(|entry| entry["digest"].as_str())
            .map(|digest| Document::Index {
                manifest: digest.to_string(),
            })
            .ok_or_else(|| ImageError::new(format!("the image has no {os}/{architecture} build")));
    }
    doc["config"]["digest"]
        .as_str()
        .map(|digest| Document::Manifest {
            config: digest.to_string(),
        })
        .ok_or_else(|| ImageError::new("the image's manifest names no config"))
}

/// The parts of an image config the container starts from.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ImageSettings {
    pub env: Vec<String>,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub working_dir: String,
    pub user: String,
    pub diff_ids: Vec<String>,
}

pub fn parse_settings(bytes: &[u8]) -> Result<ImageSettings, ImageError> {
    let doc: Value = serde_json::from_slice(bytes)
        .map_err(|error| ImageError::new(format!("the image's config is not JSON: {error}")))?;
    // `config` is absent from images built `FROM scratch` without settings.
    let config = &doc["config"];
    let strings = |value: &Value| -> Vec<String> {
        value
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let text = |value: &Value| value.as_str().unwrap_or("").to_string();
    Ok(ImageSettings {
        env: strings(&config["Env"]),
        entrypoint: strings(&config["Entrypoint"]),
        cmd: strings(&config["Cmd"]),
        working_dir: text(&config["WorkingDir"]),
        user: text(&config["User"]),
        diff_ids: strings(&doc["rootfs"]["diff_ids"]),
    })
}

/// The ID of the snapshot holding all layers: each layer's chain ID is the
/// SHA-256 of the previous one, a space and the layer's diff ID.
pub fn chain_id(diff_ids: &[String]) -> Option<String> {
    let (first, rest) = diff_ids.split_first()?;
    let mut chain = first.clone();
    for diff_id in rest {
        let hash = Sha256::digest(format!("{chain} {diff_id}"));
        chain = format!("sha256:{}", hex(&hash));
    }
    Some(chain)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_yields_the_manifest_of_the_host() {
        let index = br#"{"manifests":[
            {"digest":"sha256:aaa","platform":{"os":"linux","architecture":"arm64"}},
            {"digest":"sha256:bbb","platform":{"os":"linux","architecture":"amd64"}},
            {"digest":"sha256:ccc","platform":{"os":"unknown","architecture":"unknown"}}]}"#;
        assert_eq!(
            parse_document(index, "linux", "amd64").unwrap(),
            Document::Index {
                manifest: "sha256:bbb".to_string()
            }
        );
        let error = parse_document(index, "linux", "riscv64").unwrap_err();
        assert!(error.to_string().contains("linux/riscv64"), "{error}");
    }

    #[test]
    fn a_manifest_yields_its_config() {
        let manifest = br#"{"config":{"digest":"sha256:ccc"},"layers":[]}"#;
        assert_eq!(
            parse_document(manifest, "linux", "amd64").unwrap(),
            Document::Manifest {
                config: "sha256:ccc".to_string()
            }
        );
        assert!(parse_document(b"{}", "linux", "amd64").is_err());
        assert!(parse_document(b"nope", "linux", "amd64").is_err());
    }

    #[test]
    fn the_settings_come_from_the_config() {
        let config = br#"{"config":{"Env":["PATH=/bin","A=1"],"Entrypoint":["/e"],
            "Cmd":["x","y"],"WorkingDir":"/w","User":"app"},
            "rootfs":{"type":"layers","diff_ids":["sha256:1","sha256:2"]}}"#;
        let settings = parse_settings(config).unwrap();
        assert_eq!(settings.env, ["PATH=/bin", "A=1"]);
        assert_eq!(settings.entrypoint, ["/e"]);
        assert_eq!(settings.cmd, ["x", "y"]);
        assert_eq!(settings.working_dir, "/w");
        assert_eq!(settings.user, "app");
        assert_eq!(settings.diff_ids, ["sha256:1", "sha256:2"]);
    }

    #[test]
    fn a_config_without_settings_has_none() {
        let settings = parse_settings(br#"{"rootfs":{"diff_ids":["sha256:1"]}}"#).unwrap();
        assert_eq!(settings.entrypoint, Vec::<String>::new());
        assert_eq!(settings.working_dir, "");
        assert_eq!(settings.user, "");
    }

    #[test]
    fn chain_ids_follow_the_oci_definition() {
        assert_eq!(chain_id(&[]), None);
        assert_eq!(chain_id(&["sha256:1".into()]).unwrap(), "sha256:1");
        // sha256("sha256:1 sha256:2")
        let two = chain_id(&["sha256:1".into(), "sha256:2".into()]).unwrap();
        let expected = Sha256::digest(b"sha256:1 sha256:2");
        assert_eq!(two, format!("sha256:{}", hex(&expected)));
        let three = chain_id(&["sha256:1".into(), "sha256:2".into(), "sha256:3".into()]).unwrap();
        let expected = Sha256::digest(format!("{two} sha256:3"));
        assert_eq!(three, format!("sha256:{}", hex(&expected)));
    }
}
