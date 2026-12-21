//! The image reference as the supervisor pulls it: normalised as Docker does,
//! and either pinned to a digest or a tag that still has to be resolved.

use std::fmt;

use crate::config::model::ImageRef;

/// What selects the image in its repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selector {
    /// `sha256:…`: the image is already pinned.
    Digest(String),
    Tag(String),
}

/// A normalised reference: `registry/repository` plus a digest or a tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub registry: String,
    pub repository: String,
    pub selector: Selector,
}

impl Reference {
    /// Normalises as Docker does: `docker.io` is the registry of a short
    /// name, its single-segment repositories live under `library/`, and an
    /// image without tag or digest is `latest`. A digest wins over a tag.
    pub fn from_image_ref(image: &ImageRef) -> Self {
        let mut registry = image.registry.as_str();
        // Names Docker treats as the Hub.
        if matches!(registry, "index.docker.io" | "registry-1.docker.io") {
            registry = "docker.io";
        }
        let repository = if registry == "docker.io" && !image.repository.contains('/') {
            format!("library/{}", image.repository)
        } else {
            image.repository.clone()
        };
        let selector = match (&image.digest, &image.tag) {
            (Some(digest), _) => Selector::Digest(digest.clone()),
            (None, Some(tag)) => Selector::Tag(tag.clone()),
            (None, None) => Selector::Tag("latest".to_string()),
        };
        Reference {
            registry: registry.to_string(),
            repository,
            selector,
        }
    }

    /// The same repository, pinned to `digest`.
    pub fn pinned(&self, digest: &str) -> Reference {
        Reference {
            selector: Selector::Digest(digest.to_string()),
            ..self.clone()
        }
    }

    pub fn digest(&self) -> Option<&str> {
        match &self.selector {
            Selector::Digest(digest) => Some(digest),
            Selector::Tag(_) => None,
        }
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.selector {
            Selector::Digest(digest) => write!(f, "{}/{}@{digest}", self.registry, self.repository),
            Selector::Tag(tag) => write!(f, "{}/{}:{tag}", self.registry, self.repository),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse::parse_image_ref;

    fn normalised(value: &str) -> String {
        let image = parse_image_ref(value).expect("a valid reference");
        Reference::from_image_ref(&image).to_string()
    }

    fn digest() -> String {
        format!("sha256:{}", "ab".repeat(32))
    }

    #[test]
    fn a_short_name_is_the_hub_library_at_latest() {
        assert_eq!(normalised("nginx"), "docker.io/library/nginx:latest");
    }

    #[test]
    fn a_tag_is_kept() {
        assert_eq!(normalised("nginx:1.27"), "docker.io/library/nginx:1.27");
    }

    #[test]
    fn a_user_repository_has_no_library_prefix() {
        assert_eq!(normalised("acme/app:2"), "docker.io/acme/app:2");
    }

    #[test]
    fn an_explicit_hub_host_gets_library_too() {
        assert_eq!(
            normalised("docker.io/nginx"),
            "docker.io/library/nginx:latest"
        );
        assert_eq!(
            normalised("index.docker.io/acme/app"),
            "docker.io/acme/app:latest"
        );
    }

    #[test]
    fn another_registry_keeps_its_host_port_and_path() {
        assert_eq!(
            normalised("registry.example.com:5000/team/app:v1"),
            "registry.example.com:5000/team/app:v1"
        );
        assert_eq!(normalised("ghcr.io/acme/app"), "ghcr.io/acme/app:latest");
    }

    #[test]
    fn a_digest_is_kept_and_gets_no_latest() {
        assert_eq!(
            normalised(&format!("nginx@{}", digest())),
            format!("docker.io/library/nginx@{}", digest())
        );
    }

    #[test]
    fn a_digest_wins_over_a_tag() {
        let reference = Reference::from_image_ref(
            &parse_image_ref(&format!("ghcr.io/acme/app:v1@{}", digest())).unwrap(),
        );
        assert_eq!(reference.selector, Selector::Digest(digest()));
        assert_eq!(reference.digest(), Some(digest().as_str()));
    }

    #[test]
    fn pinning_keeps_the_repository() {
        let tagged = Reference::from_image_ref(&parse_image_ref("acme/app:v1").unwrap());
        assert_eq!(
            tagged.pinned(&digest()).to_string(),
            format!("docker.io/acme/app@{}", digest())
        );
        assert_eq!(tagged.digest(), None);
    }
}
