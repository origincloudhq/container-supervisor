//! The container supervisor's parts. The binary, `origin-container-supervisor`,
//! wires them together.

pub mod backoff;
pub mod clock;
pub mod config;
pub mod console;
pub mod https;
pub mod image;
pub mod launch;
pub mod logging;
pub mod metadata;
pub mod objects;
pub mod run;
pub mod secrets;
pub mod sidecars;
pub mod supervise;
pub mod volumes;
