//! Port of `gateway/contracts/src/retention.ts`.

pub const SECONDS_PER_DAY: i64 = 24 * 60 * 60;
pub const MILLISECONDS_PER_DAY: i64 = SECONDS_PER_DAY * 1000;
pub const RETENTION_MAX_SECONDS: i64 = 10 * 365 * SECONDS_PER_DAY;
