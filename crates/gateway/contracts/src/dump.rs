//! Request dumps. Port of the shapes in
//! `gateway/contracts/src/dump-types.ts` that other domains read.

use serde::Serialize;

/// `DumpUpstreamRef`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DumpUpstreamRef {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub hue: i64,
}
