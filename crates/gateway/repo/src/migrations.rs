//! Schema migrations, applied exactly like `applyMigrations` in
//! `platforms/node/src/migrate.ts`: every pending `*.sql` file, in filename
//! order, inside its own transaction, recorded by filename in `_migrations`.
//! Sharing that table lets the Node target and this binary run against the
//! same database in either order.

use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::Context as _;
use rusqlite::Connection;

include!(concat!(env!("OUT_DIR"), "/migrations.rs"));

/// Where migration files come from.
#[derive(Clone, Debug)]
pub enum MigrationSource {
    /// The corpus compiled into the binary.
    Embedded,
    /// A directory of `*.sql` files (`FLOWAY_MIGRATIONS_DIR`).
    Directory(PathBuf),
}

/// Names of the migrations compiled into the binary, in application order.
pub fn embedded_migration_names() -> impl Iterator<Item = &'static str> {
    EMBEDDED_MIGRATIONS.iter().map(|(name, _)| *name)
}

fn load(source: &MigrationSource) -> anyhow::Result<Vec<(String, String)>> {
    match source {
        MigrationSource::Embedded => Ok(EMBEDDED_MIGRATIONS
            .iter()
            .map(|(name, sql)| ((*name).to_owned(), (*sql).to_owned()))
            .collect()),
        MigrationSource::Directory(dir) => {
            let mut files = Vec::new();
            for entry in std::fs::read_dir(dir).with_context(|| format!("read migrations dir {}", dir.display()))? {
                let entry = entry.with_context(|| format!("read migrations dir {}", dir.display()))?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if !name.ends_with(".sql") {
                    continue;
                }
                let sql = std::fs::read_to_string(entry.path())
                    .with_context(|| format!("read migration {}", entry.path().display()))?;
                files.push((name, sql));
            }
            files.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(files)
        }
    }
}

/// Applies every pending migration and returns the names it applied.
pub fn apply_migrations(conn: &mut Connection, source: &MigrationSource) -> anyhow::Result<Vec<String>> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS _migrations (name TEXT PRIMARY KEY)")
        .context("create _migrations table")?;

    let applied: HashSet<String> = {
        let mut stmt = conn.prepare("SELECT name FROM _migrations")?;
        stmt.query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<_, _>>()?
    };

    let mut newly_applied = Vec::new();
    for (name, sql) in load(source)? {
        if applied.contains(&name) {
            continue;
        }
        // The whole file goes through sqlite's multi-statement entry point:
        // the corpus holds trigger bodies with embedded `;` and comment-only
        // tails that a hand-rolled split would break.
        conn.execute_batch("BEGIN")?;
        let result = conn
            .execute_batch(&sql)
            .and_then(|()| {
                conn.execute("INSERT INTO _migrations (name) VALUES (?1)", [&name])
                    .map(drop)
            })
            .and_then(|()| conn.execute_batch("COMMIT"));
        if let Err(err) = result {
            // SQLite already rolled back on hard errors (SQLITE_FULL, ...), in
            // which case ROLLBACK fails with "no transaction is active"; the
            // original error is the one worth reporting.
            let _ = conn.execute_batch("ROLLBACK");
            return Err(err).with_context(|| format!("apply migration {name}"));
        }
        newly_applied.push(name);
    }
    Ok(newly_applied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SqlDatabase;

    #[test]
    fn embedded_corpus_is_sorted_and_nonempty() {
        let names: Vec<_> = embedded_migration_names().collect();
        assert!(names.len() >= 129, "expected the full corpus, got {}", names.len());
        assert!(names.windows(2).all(|w| w[0] < w[1]));
    }

    #[tokio::test]
    async fn applies_full_corpus_once() {
        let db = SqlDatabase::open_in_memory().unwrap();
        let (first, second) = db
            .call(|conn| {
                let first = apply_migrations(conn, &MigrationSource::Embedded)?;
                let second = apply_migrations(conn, &MigrationSource::Embedded)?;
                Ok((first, second))
            })
            .await
            .unwrap();
        assert_eq!(first.len(), embedded_migration_names().count());
        assert!(second.is_empty());
    }

    #[tokio::test]
    async fn failed_migration_rolls_back_and_reports_file() {
        let dir = std::env::temp_dir().join(format!("floway-migrate-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("0001_ok.sql"), "CREATE TABLE a (x INTEGER);").unwrap();
        std::fs::write(
            dir.join("0002_bad.sql"),
            "CREATE TABLE b (y INTEGER); INSERT INTO missing VALUES (1);",
        )
        .unwrap();

        let db = SqlDatabase::open_in_memory().unwrap();
        let source = MigrationSource::Directory(dir.clone());
        let (err, tables, recorded) = db
            .call(move |conn| {
                let err = apply_migrations(conn, &source).unwrap_err();
                let tables: Vec<String> = conn
                    .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")?
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                let recorded: Vec<String> = conn
                    .prepare("SELECT name FROM _migrations ORDER BY name")?
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                Ok((format!("{err:#}"), tables, recorded))
            })
            .await
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(err.contains("0002_bad.sql"), "{err}");
        assert!(err.contains("no such table: missing"), "{err}");
        assert_eq!(tables, ["_migrations", "a"]);
        assert_eq!(recorded, ["0001_ok.sql"]);
    }
}
