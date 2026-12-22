//! What asks for the connection waits in line, and one thread serves the line.
//! The records that requests leave behind are committed together: a commit
//! flushes the disk several times however little it writes, and the Node
//! target makes four or five of them for each request.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context as _, anyhow};
use rusqlite::Connection;
use tokio::sync::oneshot;

use crate::{Ctx, Repo};

/// Others wait while records are written.
const MAX_RECORDS_PER_COMMIT: usize = 128;

type Call = Box<dyn FnOnce(Ctx<'_>) + Send>;

struct Record {
    write: Box<dyn FnOnce(Ctx<'_>) -> anyhow::Result<()> + Send>,
    done: oneshot::Sender<anyhow::Result<()>>,
}

#[derive(Default)]
struct Line {
    calls: Vec<Call>,
    records: Vec<Record>,
    is_served: bool,
}

#[derive(Default)]
pub(crate) struct Queue(Mutex<Line>);

impl Queue {
    fn line(&self) -> MutexGuard<'_, Line> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Everything that is waiting, or `None` after which somebody else has to
    /// serve what comes.
    fn take(&self) -> Option<(Vec<Call>, Vec<Record>)> {
        let mut line = self.line();
        if line.calls.is_empty() && line.records.is_empty() {
            line.is_served = false;
            return None;
        }
        let count = line.records.len().min(MAX_RECORDS_PER_COMMIT);
        Some((std::mem::take(&mut line.calls), line.records.drain(..count).collect()))
    }
}

impl Repo {
    /// Runs `f` with the connection on the blocking pool, also when the caller
    /// stops waiting for it.
    pub async fn call<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Ctx<'_>) -> anyhow::Result<T> + Send + 'static,
    {
        let (done, answer) = oneshot::channel();
        self.enqueue(|line| {
            line.calls.push(Box::new(move |repo| {
                let _ = done.send(f(repo));
            }));
        });
        answer.await.context("Repository task panicked or was cancelled")?
    }

    /// Runs `write` as [`Repo::call`] does, but in one transaction with what
    /// other requests record at the same time. The answer comes when all of it
    /// is committed. What `write` did before it failed is kept.
    pub async fn record<F>(&self, write: F) -> anyhow::Result<()>
    where
        F: FnOnce(Ctx<'_>) -> anyhow::Result<()> + Send + 'static,
    {
        let (done, answer) = oneshot::channel();
        let write = Box::new(write);
        self.enqueue(|line| line.records.push(Record { write, done }));
        answer.await.context("Repository task panicked or was cancelled")?
    }

    fn enqueue(&self, push: impl FnOnce(&mut Line)) {
        let was_served = {
            let mut line = self.queue().line();
            push(&mut line);
            std::mem::replace(&mut line.is_served, true)
        };
        if !was_served {
            let repo = self.clone();
            tokio::task::spawn_blocking(move || repo.serve_line());
        }
    }

    fn serve_line(&self) {
        while let Some((calls, records)) = self.queue().take() {
            for call in calls {
                // Whoever waits for the answer learns that there is none.
                let _ = catch_unwind(AssertUnwindSafe(|| self.with_connection(call)));
            }
            if !records.is_empty() {
                self.with_connection(|repo| commit_together(repo, records));
            }
        }
    }
}

fn commit_together(repo: Ctx<'_>, records: Vec<Record>) {
    if let Err(error) = begin(repo.conn) {
        return fail(records.into_iter().map(|record| record.done), &error);
    }
    let mut written = Vec::with_capacity(records.len());
    let mut records = records.into_iter();
    for Record { write, done } in records.by_ref() {
        let result =
            catch_unwind(AssertUnwindSafe(|| write(repo))).unwrap_or_else(|_| Err(anyhow!("Repository task panicked")));
        // SQLite gives a transaction up as a whole on some errors, such as a
        // full disk. <https://www.sqlite.org/lang_transaction.html>
        if repo.conn.is_autocommit() {
            let error = result
                .err()
                .unwrap_or_else(|| anyhow!("The transaction was rolled back"));
            fail(written.into_iter().map(|(done, _)| done), &error);
            let _ = done.send(Err(error));
            return commit_the_rest(repo, records.collect());
        }
        written.push((done, result));
    }
    match repo.conn.execute_batch("COMMIT") {
        Ok(()) => {
            for (done, result) in written {
                let _ = done.send(result);
            }
        }
        Err(error) => {
            let _ = repo.conn.execute_batch("ROLLBACK");
            fail(written.into_iter().map(|(done, _)| done), &error.into());
        }
    }
}

fn commit_the_rest(repo: Ctx<'_>, records: Vec<Record>) {
    if !records.is_empty() {
        commit_together(repo, records);
    }
}

/// Waits for other writers right away; a transaction that starts by reading
/// cannot.
fn begin(conn: &Connection) -> anyhow::Result<()> {
    Ok(conn.execute_batch("BEGIN IMMEDIATE")?)
}

fn fail(waiting: impl Iterator<Item = oneshot::Sender<anyhow::Result<()>>>, error: &anyhow::Error) {
    for done in waiting {
        let _ = done.send(Err(anyhow!("{error:#}")));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use floway_platform::FileStore;
    use rusqlite::params;

    use super::*;
    use crate::{SqlDatabase, SystemRepoEnv};

    struct Fixture {
        repo: Repo,
        _files: tempfile::TempDir,
    }

    async fn fixture() -> Fixture {
        let files = tempfile::tempdir().unwrap();
        let db = SqlDatabase::open_in_memory().unwrap();
        let repo = Repo::new(db, FileStore::open(files.path()).unwrap(), Arc::new(SystemRepoEnv));
        let create = |repo: Ctx<'_>| Ok(repo.conn.execute_batch("CREATE TABLE t (n INTEGER PRIMARY KEY)")?);
        repo.call(create).await.unwrap();
        Fixture { repo, _files: files }
    }

    fn insert(repo: Ctx<'_>, n: i64) -> anyhow::Result<()> {
        repo.run("INSERT INTO t VALUES (?1)", params![n]).map(drop)
    }

    /// Runs them in one transaction, which starts when all are in line.
    async fn together(repo: &Repo, writes: Vec<fn(Ctx<'_>) -> anyhow::Result<()>>) -> Vec<Result<(), String>> {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let mut waiting = Vec::new();
        let held = repo.clone();
        let hold = tokio::spawn(async move { held.call(move |_| Ok(wait.recv()?)).await });
        while !repo.queue().line().calls.is_empty() || !repo.queue().line().is_served {
            tokio::task::yield_now().await;
        }
        for write in writes {
            let repo = repo.clone();
            waiting.push(tokio::spawn(async move { repo.record(write).await }));
        }
        while repo.queue().line().records.len() < waiting.len() {
            tokio::task::yield_now().await;
        }
        go.send(()).unwrap();
        hold.await.unwrap().unwrap();
        let mut results = Vec::new();
        for result in waiting {
            results.push(result.await.unwrap().map_err(|error| format!("{error:#}")));
        }
        results
    }

    async fn kept(repo: &Repo) -> Vec<i64> {
        let read = |repo: Ctx<'_>| repo.all("SELECT n FROM t ORDER BY n", [], |row| row.get(0));
        repo.call(read).await.unwrap()
    }

    #[tokio::test]
    async fn a_write_that_fails_or_panics_does_not_take_the_others_along() {
        let Fixture { repo, _files } = fixture().await;
        let results = together(
            &repo,
            vec![
                |repo| insert(repo, 1),
                |repo| {
                    insert(repo, 2)?;
                    insert(repo, 1)
                },
                |repo| {
                    repo.atomic(|| {
                        insert(repo, 3)?;
                        insert(repo, 1)
                    })
                },
                |repo| {
                    repo.atomic(|| {
                        insert(repo, 4)?;
                        panic!("on purpose")
                    })
                },
                |repo| insert(repo, 5),
            ],
        )
        .await;
        let failed: Vec<bool> = results.iter().map(Result::is_err).collect();
        assert_eq!(failed, [false, true, true, true, false]);
        assert_eq!(kept(&repo).await, [1, 2, 5]);
    }

    #[tokio::test]
    async fn a_transaction_that_sqlite_gives_up_fails_what_was_in_it() {
        let Fixture { repo, _files } = fixture().await;
        let results = together(
            &repo,
            vec![
                |repo| insert(repo, 1),
                |repo| {
                    insert(repo, 1).or_else(|error| {
                        repo.conn.execute_batch("ROLLBACK")?;
                        Err(error)
                    })
                },
                |repo| insert(repo, 3),
            ],
        )
        .await;
        let failed: Vec<bool> = results.iter().map(Result::is_err).collect();
        assert_eq!(failed, [true, true, false]);
        assert_eq!(kept(&repo).await, [3]);
    }

    #[tokio::test]
    async fn a_call_that_panics_leaves_the_connection_usable() {
        let Fixture { repo, _files } = fixture().await;
        let panics = |repo: Ctx<'_>| -> anyhow::Result<()> {
            repo.atomic(|| {
                insert(repo, 1)?;
                panic!("on purpose")
            })
        };
        assert!(repo.call(panics).await.is_err());
        repo.call(|repo| insert(repo, 2)).await.unwrap();
        assert_eq!(kept(&repo).await, [2]);
    }
}
