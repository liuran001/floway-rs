//! Persistence layer. Mirrors `gateway/repo` in the Floway TypeScript tree.

pub mod database;
pub mod migrations;
pub mod server_secret;

pub use database::SqlDatabase;
pub use migrations::{MigrationSource, apply_migrations, embedded_migration_names};

/// Version of the SQLite library compiled into the binary.
pub fn sqlite_version() -> &'static str {
    rusqlite::version()
}
