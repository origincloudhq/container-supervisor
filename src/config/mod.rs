//! The configuration the metadata service gives the supervisor: the typed
//! model of schema versions 1 to 3 ([`model`]) and its parsing from the JSON
//! answer ([`parse`]).

pub mod model;
pub mod parse;

pub use model::{ContainerConfig, ImageConfig, Sidecar};
pub use parse::{MAIN_NAME, MAX_SIDECARS, Refusal, parse_image_config};
