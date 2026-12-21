//! Gateway runtime helpers. Mirrors `gateway/runtime` in the Floway TypeScript
//! tree.

pub mod content_encoding;

pub use content_encoding::negotiate_content_encoding;
