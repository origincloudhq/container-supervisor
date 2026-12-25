//! Ships the systemd journal to an OTLP/HTTP logs endpoint.
//!
//! [`start`] runs a thread that reads the journal from a remembered
//! [`Position`], sends the selected entries in batches and saves the position
//! once a batch is answered. **The journal is the only buffer:** at most one
//! batch is held in memory, and while the endpoint is slow or gone nothing
//! more is read. Nothing that writes to the journal ever waits for this.
//!
//! * Entries the journal dropped before they were read are counted by their
//!   sequence numbers, and one record says how many were lost.
//! * `429`, `502`, `503`, `504` and no answer at all are retried with a
//!   doubling delay, and no sooner than `Retry-After` says.
//! * Any other answer can't succeed: its batch is dropped, the
//!   [`Reporter`] hears of it once, and the next batch is held back.
//! * [`Shipper::finish`] sends what is left, for a bounded time.
//!
//! No record carries a resource: the server derives it from the credential.

mod http;
mod journal;
mod otlp;
mod position;
mod shipper;

pub use http::{HttpsTransport, Reply, Transport};
pub use journal::{Entry, Journalctl, Source};
pub use position::Position;
pub use shipper::{Config, Identifier, Reporter, Selection, Shipper, TokenSource, start};
