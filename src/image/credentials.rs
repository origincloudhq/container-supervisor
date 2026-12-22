//! The credentials of a private registry: the block's `registryCredentials`,
//! a secret version that holds a Docker config JSON.
//!
//! The secret is fetched for each pull and only the entry of the image's own
//! registry is taken from it. The credentials live in memory until the pull
//! ends: nothing here writes, keeps or prints them.

use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value};

use crate::config::model::SecretRef;
use crate::secrets::SecretFetcher;

/// The block's field, as the console names it.
const FIELD: &str = "registryCredentials";
const HUB: &str = "docker.io";
/// The key `docker login` writes for the Hub.
const HUB_KEY: &str = "https://index.docker.io/v1/";

/// A user and password for one registry. `Debug` does not print them, and it
/// has no `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    username: String,
    password: String,
}

impl Credential {
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Credential {
            username: username.into(),
            password: password.into(),
        }
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    /// `text` without the password, plain or as basic authentication sends
    /// it: a registry's error may repeat what it was sent.
    pub fn redact(&self, text: &str) -> String {
        let basic = STANDARD.encode(format!("{}:{}", self.username, self.password));
        text.replace(&basic, "<redacted>")
            .replace(&self.password, "<redacted>")
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credential(<redacted>)")
    }
}

/// What a pull has to authenticate with.
#[derive(Debug, PartialEq, Eq)]
pub enum Lookup {
    /// The block names no credentials.
    Anonymous,
    /// The Docker config has nothing for this registry.
    NoEntry,
    Found(Credential),
}

/// Where the credentials of one pull come from.
pub trait CredentialSource {
    /// The credentials for `registry`, asked for anew at every pull. An error
    /// names the field and why, and never any of the secret.
    fn lookup(&self, registry: &str) -> Result<Lookup, String>;
}

/// The block's `registryCredentials`, read with the instance's credentials.
pub struct BlockCredentials<'a> {
    pub fetcher: &'a SecretFetcher,
    pub reference: Option<&'a SecretRef>,
}

impl CredentialSource for BlockCredentials<'_> {
    fn lookup(&self, registry: &str) -> Result<Lookup, String> {
        let Some(reference) = self.reference else {
            return Ok(Lookup::Anonymous);
        };
        let payload = self
            .fetcher
            .fetch_one(FIELD, reference)
            .map_err(|error| error.to_string())?;
        from_docker_config(payload.expose(), registry)
            .map_err(|why| format!("{FIELD}: the secret is not a usable Docker config: {why}"))
    }
}

const HELPERS: &str = "it has only credHelpers or credsStore, which are not supported; \
                       the credentials must be in auths";

/// The entry of `registry`, a host with its port if it has one, in a Docker
/// config JSON. The error says where the config is wrong, never what is
/// written there.
pub fn from_docker_config(config: &[u8], registry: &str) -> Result<Lookup, String> {
    let config: Value = serde_json::from_slice(config).map_err(|error| {
        format!(
            "it is not JSON (line {}, column {})",
            error.line(),
            error.column()
        )
    })?;
    let config = config.as_object().ok_or("it is not a JSON object")?;
    let helpers = config
        .get("credsStore")
        .and_then(Value::as_str)
        .is_some_and(|store| !store.is_empty())
        || config
            .get("credHelpers")
            .and_then(Value::as_object)
            .is_some_and(|helpers| !helpers.is_empty());
    let auths = match config.get("auths") {
        Some(auths) => auths.as_object().ok_or("auths is not an object")?,
        None if helpers => return Err(HELPERS.to_string()),
        None => return Err("it has no auths".to_string()),
    };
    if helpers
        && !auths
            .values()
            .any(|e| e.as_object().is_some_and(has_credentials))
    {
        return Err(HELPERS.to_string());
    }

    let wanted = registry_of(registry);
    let mut entries: Vec<(&String, &Value)> = auths
        .iter()
        .filter(|(key, _)| registry_of(key) == wanted)
        .collect();
    if entries.is_empty() {
        return Ok(Lookup::NoEntry);
    }
    // Several keys may name one registry: one with credentials first, then the
    // one written as the image's, then the one `docker login` writes.
    entries.sort_by_key(|(key, entry)| {
        (
            !entry.as_object().is_some_and(has_credentials),
            key.as_str() != registry,
            key.as_str() != HUB_KEY,
        )
    });
    let at = |why: &str| format!("the entry for {registry} {why}");
    let entry = entries[0]
        .1
        .as_object()
        .ok_or_else(|| at("is not an object"))?;
    let text = |name: &str| match entry.get(name) {
        None => Ok(""),
        Some(value) => value
            .as_str()
            .ok_or_else(|| at(&format!("has a {name} that is not a string"))),
    };

    if !text("identitytoken")?.is_empty() {
        return Err(at(
            "has an identitytoken, which is not supported; use auth, or username and password",
        ));
    }
    let auth = text("auth")?;
    let (username, password) = if auth.is_empty() {
        (text("username")?.to_string(), text("password")?.to_string())
    } else {
        let decoded = STANDARD
            .decode(auth.trim())
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .ok_or_else(|| at("has an auth that is not base64 of user:password"))?;
        let (username, password) = decoded
            .split_once(':')
            .ok_or_else(|| at("has an auth that is not base64 of user:password"))?;
        // As Docker reads it.
        (
            username.to_string(),
            password.trim_end_matches('\0').to_string(),
        )
    };
    if username.is_empty() || password.is_empty() {
        return Err(at("has no auth, and no username with a password"));
    }
    Ok(Lookup::Found(Credential { username, password }))
}

fn has_credentials(entry: &Map<String, Value>) -> bool {
    ["auth", "username", "password", "identitytoken"]
        .iter()
        .any(|name| {
            entry
                .get(*name)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty())
        })
}

/// The registry a key of `auths` names: its host and port, without the scheme
/// and path Docker may write, and the Hub's names as one.
fn registry_of(key: &str) -> String {
    let key = key.split_once("://").map_or(key, |(_, rest)| rest);
    let host = key.split('/').next().unwrap_or(key).to_ascii_lowercase();
    match host.as_str() {
        "index.docker.io" | "registry-1.docker.io" => HUB.to_string(),
        _ => host,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const PASSWORD: &str = "origin-registry-password-7f3a";

    fn auth() -> String {
        STANDARD.encode(format!("alice:{PASSWORD}"))
    }

    fn lookup(config: Value, registry: &str) -> Result<Lookup, String> {
        from_docker_config(config.to_string().as_bytes(), registry)
    }

    fn found() -> Lookup {
        Lookup::Found(Credential::new("alice", PASSWORD))
    }

    #[test]
    fn auth_or_username_and_password_are_read() {
        for entry in [
            json!({ "auth": auth() }),
            json!({ "username": "alice", "password": PASSWORD }),
            json!({ "auth": auth(), "username": "ignored", "email": "a@example.com" }),
        ] {
            let config = json!({ "auths": { "registry.example.com": entry } });
            assert_eq!(lookup(config, "registry.example.com").unwrap(), found());
        }
    }

    #[test]
    fn a_password_may_have_colons() {
        let config =
            json!({ "auths": { "r.example.com": { "auth": STANDARD.encode("u:a:b:c") } } });
        assert_eq!(
            lookup(config, "r.example.com").unwrap(),
            Lookup::Found(Credential::new("u", "a:b:c"))
        );
    }

    #[test]
    fn keys_are_taken_as_docker_writes_them() {
        for (key, registry) in [
            ("https://registry.example.com/v2/", "registry.example.com"),
            ("http://registry.example.com", "registry.example.com"),
            ("Registry.Example.com/team", "registry.example.com"),
            ("registry.example.com:5000", "registry.example.com:5000"),
            ("docker.io", "docker.io"),
            ("index.docker.io", "docker.io"),
            ("https://index.docker.io/v1/", "docker.io"),
        ] {
            let config = json!({ "auths": { key: { "auth": auth() } } });
            assert_eq!(lookup(config, registry).unwrap(), found(), "{key}");
        }
    }

    #[test]
    fn only_the_entry_of_the_images_registry_is_used() {
        let config = json!({ "auths": {
            "registry.example.com": { "auth": auth() },
            "other.example.com:5000": { "auth": "not even base64" },
        } });
        for registry in [
            "registry.example.com:5000",
            "other.example.com",
            "example.com",
            "docker.io",
        ] {
            assert_eq!(lookup(config.clone(), registry).unwrap(), Lookup::NoEntry);
        }
        assert_eq!(lookup(config, "registry.example.com").unwrap(), found());
    }

    #[test]
    fn of_two_keys_of_one_registry_the_one_with_credentials_is_used() {
        let config = json!({ "auths": {
            "docker.io": {},
            "https://index.docker.io/v1/": { "auth": auth() },
        } });
        assert_eq!(lookup(config, "docker.io").unwrap(), found());
    }

    #[test]
    fn helpers_alone_are_refused_by_name() {
        for config in [
            json!({ "credsStore": "desktop" }),
            json!({ "credHelpers": { "r.example.com": "ecr-login" } }),
            json!({ "credsStore": "desktop", "auths": { "r.example.com": {} } }),
        ] {
            let error = lookup(config, "r.example.com").unwrap_err();
            assert!(
                error.contains("credHelpers or credsStore, which are not supported"),
                "{error}"
            );
        }
        let beside = json!({ "credsStore": "d", "auths": { "r.example.com": { "auth": auth() } } });
        assert_eq!(lookup(beside, "r.example.com").unwrap(), found());
    }

    #[test]
    fn an_identity_token_is_refused_by_name() {
        let config = json!({ "auths": { "r.example.com": { "identitytoken": PASSWORD } } });
        let error = lookup(config, "r.example.com").unwrap_err();
        assert!(error.contains("identitytoken, which is not supported"));
        assert!(!error.contains(PASSWORD));
    }

    #[test]
    fn a_malformed_config_says_where_and_never_what() {
        let no_colon = STANDARD.encode(PASSWORD);
        let cases = [
            format!("{{\"auths\": {PASSWORD}}}"),
            format!("\"{PASSWORD}\""),
            json!({ "auths": PASSWORD }).to_string(),
            json!({ "password": PASSWORD }).to_string(),
            json!({ "auths": { "r.io": PASSWORD } }).to_string(),
            json!({ "auths": { "r.io": { "auth": PASSWORD } } }).to_string(),
            json!({ "auths": { "r.io": { "auth": no_colon } } }).to_string(),
            json!({ "auths": { "r.io": { "password": PASSWORD } } }).to_string(),
            json!({ "auths": { "r.io": { "username": [PASSWORD] } } }).to_string(),
            json!({ "auths": { "r.io": {} } }).to_string(),
        ];
        for config in cases {
            let error = from_docker_config(config.as_bytes(), "r.io").unwrap_err();
            for secret in [PASSWORD, &no_colon] {
                assert!(!error.contains(secret), "{error}");
            }
        }
        let error = from_docker_config(b"{\n  nope", "r.io").unwrap_err();
        assert!(error.contains("line 2, column 3"), "{error}");
    }

    #[test]
    fn credentials_are_not_printed_and_are_cut_out_of_messages() {
        let credential = Credential::new("alice", PASSWORD);
        assert!(!format!("{credential:?} {:?}", found()).contains(PASSWORD));
        let echoed = format!("401: Basic {} / {PASSWORD}", auth());
        assert_eq!(
            credential.redact(&echoed),
            "401: Basic <redacted> / <redacted>"
        );
    }
}
