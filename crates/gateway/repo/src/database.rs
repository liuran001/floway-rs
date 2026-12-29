//! The SQLite handle, configured like `createNodeSqliteDatabase` in
//! `platforms/node/src/node-sqlite-database.ts` so the Rust binary and the Node
//! target can take turns on the same database file.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use parking_lot::{FairMutex, Mutex};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};
use tokio::sync::Semaphore;

/// How SQLite keeps a commit whole, which is a property of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalMode {
    /// What a new file has, and what the Node target makes: readers and the
    /// writer keep each other out, and a commit flushes the disk several times.
    Delete,
    /// Reading goes on while something is written, and a commit flushes the
    /// disk once. <https://www.sqlite.org/wal.html>
    Wal,
}

impl JournalMode {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "delete" => Some(Self::Delete),
            "wal" => Some(Self::Wal),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Delete => "delete",
            Self::Wal => "wal",
        }
    }
}

/// How many threads may read at the same time.
const MAX_READERS: usize = 4;

/// The log is cut to this after a write that made it longer.
const MAX_IDLE_LOG_BYTES: i64 = 64 * 1024 * 1024;

/// Connections that only read, for a database with a write-ahead log.
#[derive(Debug)]
struct Readers {
    path: PathBuf,
    idle: Mutex<Vec<Connection>>,
    free: Semaphore,
}

impl Readers {
    fn open(&self) -> anyhow::Result<Connection> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&self.path, flags)
            .with_context(|| format!("open SQLite database {} for reading", self.path.display()))?;
        configure(&conn)?;
        Ok(conn)
    }

    /// All that `f` reads is of one moment. A connection that `f` panics with
    /// is closed.
    fn read<T>(&self, f: impl FnOnce(&Connection) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let idle = self.idle.lock().pop();
        let conn = match idle {
            Some(conn) => conn,
            None => self.open()?,
        };
        conn.execute_batch("BEGIN").context("begin to read")?;
        let result = f(&conn);
        conn.execute_batch("ROLLBACK").context("end reading")?;
        self.idle.lock().push(conn);
        result
    }
}

/// One connection shared by the whole process, as on the Node target. Work
/// runs on the blocking pool so SQLite never stalls the async executor.
///
/// Of this server only: with a write-ahead log, others read beside it.
#[derive(Clone, Debug)]
pub struct SqlDatabase {
    readers: Option<Arc<Readers>>,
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
            readers: None,
            conn: Arc::new(FairMutex::new(conn)),
        })
    }

    /// An in-memory database, for tests.
    pub fn open_in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory().context("open in-memory SQLite database")?;
        configure(&conn)?;
        Ok(Self {
            readers: None,
            conn: Arc::new(FairMutex::new(conn)),
        })
    }

    /// Gives the file the journal mode that is asked for, if one is, and lets
    /// others read beside the writer if the file has a write-ahead log.
    pub fn with_journal(self, wanted: Option<JournalMode>) -> anyhow::Result<Self> {
        let (mode, path) = self.with_connection(|conn| {
            if let Some(wanted) = wanted {
                let sql = format!("PRAGMA journal_mode = {}", wanted.name());
                let mode: String = conn
                    .query_row(&sql, [], |row| row.get(0))
                    .with_context(|| sql.clone())?;
                let name = wanted.name();
                ensure!(mode == name, "{sql}: SQLite keeps the mode {mode:?} for this file");
            }
            let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
            let mode = JournalMode::from_name(&mode);
            if mode == Some(JournalMode::Wal) {
                conn.pragma_update(None, "journal_size_limit", MAX_IDLE_LOG_BYTES)?;
            }
            anyhow::Ok((mode, conn.path().map(PathBuf::from)))
        })?;
        let readers = path.filter(|_| mode == Some(JournalMode::Wal)).map(|path| {
            Arc::new(Readers {
                path,
                idle: Mutex::default(),
                free: Semaphore::new(MAX_READERS),
            })
        });
        Ok(Self { readers, ..self })
    }

    /// Moves what the write-ahead log holds into the database file, so that
    /// the file is whole by itself. Without that log there is nothing to do.
    pub fn settle(&self) -> anyhow::Result<()> {
        if self.readers.is_none() {
            return Ok(());
        }
        self.with_connection(|conn| {
            // Those who still read are not waited for long.
            conn.busy_timeout(Duration::from_secs(1))?;
            let is_busy: bool = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
            ensure!(!is_busy, "the write-ahead log is still read");
            Ok(())
        })
    }

    /// Whether others can read beside the writer.
    pub(crate) fn has_readers(&self) -> bool {
        self.readers.is_some()
    }

    /// Runs `f`, which only reads, on the blocking pool: with the connection
    /// of the writer if nobody has it, since that one has at hand what it read
    /// before, and else with one of those beside it. What such a connection
    /// has at hand is out of date after every write.
    pub(crate) async fn read<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> anyhow::Result<T> + Send + 'static,
    {
        let readers = self.readers.clone().context("this database has one connection")?;
        let _turn = readers.free.acquire().await?;
        let (served, own) = (Arc::clone(&readers), Arc::clone(&self.conn));
        let read = move || match own.try_lock() {
            Some(conn) => f(&conn),
            None => served.read(f),
        };
        tokio::task::spawn_blocking(read)
            .await
            .context("SQLite task panicked or was cancelled")?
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
        let database = self.clone();
        tokio::task::spawn_blocking(move || database.call_blocking(f))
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
