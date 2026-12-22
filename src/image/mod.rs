//! Getting the block's image into containerd's content store, pinned to one
//! digest for the lifetime of the instance.
//!
//! The OS updates by replacement, so a running instance must not change what
//! it runs when a tag moves in the registry:
//!
//! * an image given by digest is pulled by that digest;
//! * a tag is resolved at the instance's first pull. The digest is recorded
//!   on the state partition ([`record`]) and every later start, reboots
//!   included, pulls the recorded digest.
//!
//! [`ensure_image`] does not return before the image is there: a registry
//! that is down or an image that does not exist is written to the console
//! and tried again with a backoff, because there is nothing else to do
//! without the image.
//!
//! A private registry's [`credentials`] are looked up anew before every pull
//! and dropped when it ends, so a corrected secret takes effect at the next
//! retry.

pub mod containerd;
pub mod credentials;
pub mod record;
pub mod reference;

use crate::backoff::Backoff;
use crate::clock::Clock;
use crate::config::model::ImageRef;
use crate::console::Console;
use credentials::{Credential, CredentialSource, Lookup};
use record::{DigestRecord, Recorded, is_digest};
use reference::{Reference, Selector};
use std::fmt;

/// Why a pull failed, in the words of the registry or of containerd.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullError(String);

impl PullError {
    pub fn new(message: impl Into<String>) -> Self {
        PullError(message.into())
    }
}

impl fmt::Display for PullError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PullError {}

/// Fetches an image into the content store.
pub trait ImagePuller {
    /// Pulls `reference` for the host's platform and answers the digest it
    /// resolved to: the one of the image's manifest or index, as the
    /// registry served it. `credential` is for the reference's registry, for
    /// this pull only.
    fn pull(
        &mut self,
        reference: &Reference,
        credential: Option<&Credential>,
    ) -> Result<String, PullError>;
}

/// An image in the content store, by the digest it is pinned to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedImage {
    /// The reference as the block gave it, normalised.
    pub requested: Reference,
    /// The same repository at the digest that runs.
    pub pinned: Reference,
}

/// Pulls the block's image and answers what is pinned. Everything the
/// customer needs to tell what runs is written to the console before it
/// returns.
pub fn ensure_image(
    image: &ImageRef,
    puller: &mut impl ImagePuller,
    credentials: &impl CredentialSource,
    record: &DigestRecord,
    clock: &impl Clock,
    console: &Console,
) -> PinnedImage {
    let requested = Reference::from_image_ref(image);
    let mut backoff = Backoff::standard();
    let mut retry = |what: &str, error: &dyn fmt::Display| {
        let delay = backoff.next_delay();
        console.supervisor(&format!(
            "{what} failed: {error}; trying again in {} s",
            delay.as_secs()
        ));
        clock.sleep(delay);
    };

    let pinned = loop {
        match pin(&requested, puller, credentials, record, console) {
            Ok(pinned) => break pinned,
            Err(failure) => retry(&failure.what, &failure.error),
        }
    };

    console.supervisor(&format!("pulling image {pinned}"));
    loop {
        match pull(&pinned, puller, credentials, console) {
            Ok(digest) if Some(digest.as_str()) == pinned.digest() => break,
            Ok(digest) => retry(
                &format!("pull of image {pinned}"),
                &format!("the registry served {digest}"),
            ),
            Err(error) => retry(&format!("pull of image {pinned}"), &error),
        }
    }
    if requested.selector != pinned.selector {
        console.supervisor(&format!("image {requested} runs as {pinned}"));
    }
    console.supervisor(&format!("image {pinned} is in the content store"));
    PinnedImage { requested, pinned }
}

struct PinFailure {
    what: String,
    error: String,
}

/// One pull, with the credentials looked up for it.
fn pull(
    reference: &Reference,
    puller: &mut impl ImagePuller,
    credentials: &impl CredentialSource,
    console: &Console,
) -> Result<String, PullError> {
    let credential = match credentials
        .lookup(&reference.registry)
        .map_err(PullError::new)?
    {
        Lookup::Anonymous => None,
        Lookup::NoEntry => {
            console.supervisor(&format!(
                "registryCredentials has no entry for {}; pulling without credentials",
                reference.registry
            ));
            None
        }
        Lookup::Found(credential) => Some(credential),
    };
    puller
        .pull(reference, credential.as_ref())
        .map_err(|error| match &credential {
            Some(credential) => PullError::new(credential.redact(&error.0)),
            None => error,
        })
}

/// The reference pinned to a digest: the one given, the one recorded, or the
/// tag's resolution, which is recorded first.
fn pin(
    requested: &Reference,
    puller: &mut impl ImagePuller,
    credentials: &impl CredentialSource,
    record: &DigestRecord,
    console: &Console,
) -> Result<Reference, PinFailure> {
    let Selector::Tag(_) = &requested.selector else {
        return Ok(requested.clone());
    };
    let key = requested.to_string();
    match record.read(&key) {
        Ok(Recorded::Digest(digest)) => {
            console.supervisor(&format!(
                "image {requested} was resolved to {digest} at this instance's first pull; \
                 using that"
            ));
            return Ok(requested.pinned(&digest));
        }
        Ok(Recorded::Absent) => {}
        Ok(Recorded::Unreadable(why)) => console.supervisor(&format!(
            "the record of the image's digest cannot be used ({why}); resolving {requested} again"
        )),
        Err(error) => {
            return Err(PinFailure {
                what: "reading the record of the image's digest".to_string(),
                error: error.to_string(),
            });
        }
    }

    console.supervisor(&format!(
        "resolving {requested}: it is pinned to one digest for this instance"
    ));
    let digest = pull(requested, puller, credentials, console).map_err(|error| PinFailure {
        what: format!("pull of image {requested}"),
        error: error.to_string(),
    })?;
    if !is_digest(&digest) {
        return Err(PinFailure {
            what: format!("pull of image {requested}"),
            error: "the registry's answer has no usable digest".to_string(),
        });
    }
    // Not running on an unrecorded digest: after a reboot a moved tag would
    // be a different image.
    record.write(&key, &digest).map_err(|error| PinFailure {
        what: "recording the image's digest on the state partition".to_string(),
        error: error.to_string(),
    })?;
    console.supervisor(&format!("{requested} resolved to {digest}, recorded"));
    Ok(requested.pinned(&digest))
}

#[cfg(test)]
mod tests;
