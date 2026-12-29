//! Persistence layer. Mirrors `gateway/repo` in the Floway TypeScript tree.

pub mod access_records;
pub mod accounts;
pub mod agent_setup;
pub mod api_keys;
pub mod ctx;
pub mod database;
pub mod delegation;
pub mod expiration_sweeps;
pub mod image_cache;
pub mod invitation_codes;
pub mod key_limits;
pub mod migrations;
pub mod model_aliases;
pub mod monitoring;
pub mod openai_responses;
pub mod performance;
pub mod proxies;
mod queue;
pub mod request_logs;
pub mod row;
pub mod scheduled_maintenance;
pub mod server_secret;
pub mod settings;
pub mod spilled_files;
pub mod upstream_groups;
pub mod upstreams;
pub mod usage;
pub mod users;

pub use ctx::{Ctx, Repo, RepoEnv, RepoState, SystemRepoEnv};
pub use database::{JournalMode, SqlDatabase};
pub use migrations::{MigrationSource, apply_migrations, embedded_migration_names};

/// Version of the SQLite library compiled into the binary.
pub fn sqlite_version() -> &'static str {
    rusqlite::version()
}
