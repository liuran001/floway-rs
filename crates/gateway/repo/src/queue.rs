//! What asks for the connection waits in line, and one thread serves the line.
//! The records that requests leave behind are committed together: a commit
//! flushes the disk several times however little it writes, and the Node
//! target makes four or five of them for each request.
//!
//! Nobody can read during a commit, so a request that arrives right after
//! another one would wait for the records of that one. Records that nobody
//! waits for are therefore held back for a moment.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use rusqlite::Connection;
use tokio::sync::oneshot;

use crate::{Ctx, Repo};

/// Others wait while records are written.
const MAX_RECORDS_PER_COMMIT: usize = 128;

/// How long a record that nobody waits for is held back.
const MAX_DELAY: Duration = Duration::from_millis(50);

type Call = Box<dyn FnOnce(Ctx<'_>) + Send>;

struct Record {
    write: Box<dyn FnOnce(Ctx<'_>) -> anyhow::Result<()> + Send>,
    done: oneshot::Sender<anyhow::Result<()>>,
}

#[derive(Default)]
struct Line {
    calls: Vec<Call>,
    records: Vec<Record>,
    /// When the records are to be written, while there are any.
    due: Option<Instant>,
    is_served: bool,
}

impl Line {
    fn record(&mut self, record: Record, delay: Duration) {
        self.records.push(record);
        let due = Instant::now() + delay;
        self.due = Some(self.due.map_or(due, |earlier| earlier.min(due)));
    }
}

#[derive(Default)]
pub(crate) struct Queue {
    line: Mutex<Line>,
    changed: Condvar,
}

impl Queue {
    fn line(&self) -> MutexGuard<'_, Line> {
        self.line.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What is to be done next, or `None` after which somebody else has to
    /// serve what comes.
    fn take(&self) -> Option<(Vec<Call>, Vec<Record>)> {
        let mut line = self.line();
        loop {
            let calls = std::mem::take(&mut line.calls);
            let Some(due) = line.due else {
                line.is_served = !calls.is_empty();
                return line.is_served.then_some((calls, Vec::new()));
            };
            let delay = due.saturating_duration_since(Instant::now());
            if delay.is_zero() || line.records.len() >= MAX_RECORDS_PER_COMMIT {
                let count = line.records.len().min(MAX_RECORDS_PER_COMMIT);
                let records = line.records.drain(..count).collect();
                if line.records.is_empty() {
                    line.due = None;
                }
                return Some((calls, records));
            }
            if !calls.is_empty() {
                return Some((calls, Vec::new()));
            }
            let waited = self.changed.wait_timeout(line, delay);
            line = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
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

    /// [`Repo::call`] for an `f` that only reads. It does not wait for what is
    /// being written if the database has a write-ahead log, but finds all that
    /// was answered to be written.
    pub async fn read<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Ctx<'_>) -> anyhow::Result<T> + Send + 'static,
    {
        if !self.database().has_readers() {
            return self.call(move |repo| without_writing(repo, f)).await;
        }
        let repo = self.clone();
        let read = move |conn: &Connection| repo.with_reader(conn, |repo| without_writing(repo, f));
        self.database().read(read).await
    }

    /// Runs `write` as [`Repo::call`] does, but in one transaction with what
    /// other requests record at the same time. The answer comes when all of it
    /// is committed. What `write` did before it failed is kept.
    pub async fn record<F>(&self, write: F) -> anyhow::Result<()>
    where
        F: FnOnce(Ctx<'_>) -> anyhow::Result<()> + Send + 'static,
    {
        self.record_within(Duration::ZERO, write).await
    }

    /// [`Repo::record`] for what no request waits for: the write may be held
    /// back for a moment.
    pub async fn record_in_background<F>(&self, write: F) -> anyhow::Result<()>
    where
        F: FnOnce(Ctx<'_>) -> anyhow::Result<()> + Send + 'static,
    {
        self.record_within(MAX_DELAY, write).await
    }

    async fn record_within<F>(&self, delay: Duration, write: F) -> anyhow::Result<()>
    where
        F: FnOnce(Ctx<'_>) -> anyhow::Result<()> + Send + 'static,
    {
        let (done, answer) = oneshot::channel();
        let write = Box::new(write);
        self.enqueue(|line| line.record(Record { write, done }, delay));
        answer.await.context("Repository task panicked or was cancelled")?
    }

    fn enqueue(&self, push: impl FnOnce(&mut Line)) {
        let was_served = {
            let mut line = self.queue().line();
            push(&mut line);
            std::mem::replace(&mut line.is_served, true)
        };
        if was_served {
            self.queue().changed.notify_one();
        } else {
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

/// Has tests find an `f` that writes although it was to read.
fn without_writing<T>(repo: Ctx<'_>, f: impl FnOnce(Ctx<'_>) -> anyhow::Result<T>) -> anyhow::Result<T> {
    if !cfg!(debug_assertions) {
        return f(repo);
    }
    repo.conn.pragma_update(None, "query_only", true)?;
    let result = catch_unwind(AssertUnwindSafe(|| f(repo)));
    repo.conn.pragma_update(None, "query_only", false)?;
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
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
        let (started, is_held) = oneshot::channel();
        let mut waiting = Vec::new();
        let held = repo.clone();
        let hold = move |_: Ctx<'_>| {
            let _ = started.send(());
            Ok(wait.recv()?)
        };
        let hold = tokio::spawn(async move { held.call(hold).await });
        is_held.await.unwrap();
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
    async fn a_record_that_is_held_back_goes_along_with_one_that_is_not() {
        let Fixture { repo, _files } = fixture().await;
        let held = repo.clone();
        let started = Instant::now();
        let held = tokio::spawn(async move { held.record_in_background(|repo| insert(repo, 1)).await });
        while repo.queue().line().records.is_empty() {
            tokio::task::yield_now().await;
        }
        let is_seen_before = kept(&repo).await == [1];
        assert!(!is_seen_before || started.elapsed() >= MAX_DELAY);
        repo.record(|repo| insert(repo, 2)).await.unwrap();
        assert_eq!(kept(&repo).await, [1, 2]);
        held.await.unwrap().unwrap();
        repo.record_in_background(|repo| insert(repo, 3)).await.unwrap();
        assert_eq!(kept(&repo).await, [1, 2, 3]);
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
