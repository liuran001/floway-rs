//! Access records: principals, scopes, permission values, and
//! which of them decide. Mirrors
//! `gateway/access-control` in the Floway TypeScript tree.

pub mod authority;
pub mod resolution;
pub mod schemas;
pub mod types;

pub use authority::*;
pub use resolution::*;
pub use types::*;
