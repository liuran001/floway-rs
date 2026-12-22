//! The SQLite handle, configured like `createNodeSqliteDatabase` in
//! `platforms/node/src/node-sqlite-database.ts` so the Rust binary and the Node
//! target can take turns on the same database file.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;
use parking_lot::FairMutex;
use rusqlite::Connection;
use rusqlite::config::DbConfig;

/// One connection shared by the whole process, as on the Node target. Work
/// runs on the blocking pool so SQLite never stalls the async executor.
#[derive(Clone, Debug)]
pub struct SqlDatabase {
    /// Fair, or the thread that serves [`crate::Repo::call`] would take it
    /// again and again from under those who wait.
    conn: Arc<FairMutex<Connection>>,
}

impl SqlDatabase {
    /// Opens (creating if absent) the database file. The parent directory must
    /// already exist, matching `new DatabaseSync(path)`.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("open SQLite database {}", path.display()))?;
        configure(&conn)?;
        Ok(Self {
            conn: Arc::new(FairMutex::new(conn)),
        })
    }

    /// An in-memory database, for tests.
    pub fn open_in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory().context("open in-memory SQLite database")?;
        configure(&conn)?;
        Ok(Self {
            conn: Arc::new(FairMutex::new(conn)),
        })
    }

    /// The connection itself, for synchronous single-owner use (tests and
    /// offline tools). Fails while a clone of this handle is alive.
    pub fn into_connection(self) -> Connection {
        Arc::try_unwrap(self.conn)
            .expect("no other handle to the SQLite connection")
            .into_inner()
    }

    /// Runs `f` with exclusive access to the connection on the blocking pool.
    pub async fn call<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || Self { conn }.call_blocking(f))
            .await
            .context("SQLite task panicked or was cancelled")?
    }

    /// Runs `f` with exclusive access to the connection on this thread, which
    /// must not be an async one.
    pub fn call_blocking<T>(&self, f: impl FnOnce(&mut Connection) -> anyhow::Result<T>) -> anyhow::Result<T> {
        self.with_connection(f)
    }

    /// What panicked while it held the connection has rolled back, see
    /// [`crate::Ctx::atomic`].
    pub(crate) fn with_connection<T>(&self, f: impl FnOnce(&mut Connection) -> T) -> T {
        f(&mut self.conn.lock())
    }
}

/// `node:sqlite` defaults: foreign keys enforced and double-quoted string
/// literals rejected in both DML and DDL.
/// <https://nodejs.org/api/sqlite.html#new-databasesyncpath-options>
fn configure(conn: &Connection) -> anyhow::Result<()> {
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)
        .context("disable DQS for DML")?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DDL, false)
        .context("disable DQS for DDL")?;
    conn.execute_batch("PRAGMA foreign_keys = ON")
        .context("enable foreign keys")?;
    // The Node adapter keeps an LRU of 256 compiled statements.
    conn.set_prepared_statement_cache_capacity(256);
    Ok(())
}
