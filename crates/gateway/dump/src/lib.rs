//! Request logs and dumps: what is recorded of a request, how it is stored
//! and how the dashboard reads it. Mirrors `gateway/dump` in the Floway
//! TypeScript tree.
//!
//! Files are written and read on the blocking pool, slice by slice.

pub mod accumulator;
pub mod broker;
mod capture;
mod events;
mod http_capture;
pub mod record;
mod spill;
mod store;
pub mod ulid;
mod wire;

pub use accumulator::{CapturedResponse, DumpAccumulator, Dumps, RequestLogConfig, RequestSnapshot};
pub use broker::DumpBroker;
pub use events::DumpEvents;
pub use store::{DumpListOptions, DumpStore, DumpWireStream, SeenUpstreams};
pub use ulid::ulid;
