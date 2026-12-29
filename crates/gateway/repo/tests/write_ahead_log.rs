//! Reading beside the writer, which this server does where the database has a
//! write-ahead log.

use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::Duration;

use anyhow::Result;
use floway_gateway_repo::{Ctx, JournalMode, Repo, SqlDatabase, SystemRepoEnv};
use floway_platform::FileStore;
use tokio::task::JoinHandle;

fn open(directory: &Path, mode: Option<JournalMode>) -> Repo {
    let db = SqlDatabase::open(&directory.join("floway.db")).unwrap();
    let files = FileStore::open(directory.join("files")).unwrap();
    Repo::new(db.with_journal(mode).unwrap(), files, Arc::new(SystemRepoEnv))
}

fn create(repo: Ctx<'_>) -> Result<()> {
    Ok(repo.conn.execute_batch("CREATE TABLE t (n INTEGER PRIMARY KEY)")?)
}

fn insert(repo: Ctx<'_>) -> Result<()> {
    repo.run("INSERT INTO t DEFAULT VALUES", []).map(drop)
}

fn count(repo: Ctx<'_>) -> Result<i64> {
    Ok(repo.conn.query_row("SELECT count(*) FROM t", [], |row| row.get(0))?)
}

fn mode(repo: Ctx<'_>) -> Result<String> {
    Ok(repo.conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?)
}

/// Has the connection of the writer until told otherwise, after `f` ran in a
/// transaction.
async fn hold(repo: &Repo, f: fn(Ctx<'_>) -> Result<()>) -> (Sender<()>, JoinHandle<Result<()>>) {
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let (started, is_held) = tokio::sync::oneshot::channel();
    let repo = repo.clone();
    let write = move |repo: Ctx<'_>| {
        repo.atomic(|| {
            f(repo)?;
            let _ = started.send(());
            Ok(wait.recv()?)
        })
    };
    let holding = tokio::spawn(async move { repo.call(write).await });
    is_held.await.unwrap();
    (go, holding)
}

#[tokio::test]
async fn reads_beside_a_write_and_after_it() {
    let directory = tempfile::tempdir().unwrap();
    let repo = open(directory.path(), Some(JournalMode::Wal));
    repo.call(create).await.unwrap();
    repo.call(insert).await.unwrap();
    assert_eq!(repo.read(count).await.unwrap(), 1);

    let (go, writing) = hold(&repo, insert).await;
    // More than there are readers.
    let reading = futures_util::future::join_all((0..20).map(|_| repo.read(count)));
    let seen = tokio::time::timeout(Duration::from_secs(5), reading).await;
    for seen in seen.expect("no wait for the writer") {
        assert_eq!(seen.unwrap(), 1);
    }
    go.send(()).unwrap();
    writing.await.unwrap().unwrap();
    assert_eq!(repo.read(count).await.unwrap(), 2);
}

#[tokio::test]
async fn reading_is_of_one_moment_and_writes_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let repo = open(directory.path(), Some(JournalMode::Wal));
    repo.call(create).await.unwrap();

    let (release, holding) = hold(&repo, |_| Ok(())).await;
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let (started, is_reading) = tokio::sync::oneshot::channel();
    let reader = repo.clone();
    let reading = tokio::spawn(async move {
        let read = move |repo: Ctx<'_>| {
            let before = count(repo)?;
            let _ = started.send(());
            wait.recv()?;
            Ok((before, count(repo)?))
        };
        reader.read(read).await
    });
    is_reading.await.unwrap();
    release.send(()).unwrap();
    holding.await.unwrap().unwrap();
    repo.call(insert).await.unwrap();
    go.send(()).unwrap();
    assert_eq!(reading.await.unwrap().unwrap(), (0, 0));

    // With the connection of the writer, and beside it.
    assert!(repo.read(insert).await.is_err());
    let (release, holding) = hold(&repo, |_| Ok(())).await;
    assert!(repo.read(insert).await.is_err());
    let panicked = repo.read(|_| -> Result<()> { panic!("on purpose") }).await;
    assert!(panicked.is_err());
    release.send(()).unwrap();
    holding.await.unwrap().unwrap();
    assert!(repo.read(insert).await.is_err());
    let panicked = repo.read(|_| -> Result<()> { panic!("on purpose") }).await;
    assert!(panicked.is_err());
    assert_eq!(repo.read(count).await.unwrap(), 1);
}

/// With one connection too, in tests.
#[tokio::test]
async fn what_writes_is_no_read() {
    let directory = tempfile::tempdir().unwrap();
    let repo = open(directory.path(), None);
    repo.call(create).await.unwrap();
    assert_eq!(repo.call(mode).await.unwrap(), "delete");
    assert!(repo.read(insert).await.is_err());
    repo.call(insert).await.unwrap();
    assert_eq!(repo.read(count).await.unwrap(), 1);
}

#[tokio::test]
async fn the_file_is_whole_after_a_crash_and_after_settling() {
    let directory = tempfile::tempdir().unwrap();
    let repo = open(directory.path(), Some(JournalMode::Wal));
    repo.call(create).await.unwrap();
    repo.call(insert).await.unwrap();

    // What a killed process leaves behind.
    let crashed = tempfile::tempdir().unwrap();
    for name in ["floway.db", "floway.db-wal"] {
        std::fs::copy(directory.path().join(name), crashed.path().join(name)).unwrap();
    }
    let recovered = open(crashed.path(), None);
    assert_eq!(recovered.read(count).await.unwrap(), 1);

    repo.database().settle().unwrap();
    let alone = tempfile::tempdir().unwrap();
    std::fs::copy(directory.path().join("floway.db"), alone.path().join("floway.db")).unwrap();
    let copied = open(alone.path(), None);
    assert_eq!(copied.read(count).await.unwrap(), 1);
    assert_eq!(copied.call(mode).await.unwrap(), "wal");
}

#[tokio::test]
async fn a_file_goes_back_to_the_journal_of_the_node_target() {
    let directory = tempfile::tempdir().unwrap();
    let repo = open(directory.path(), Some(JournalMode::Wal));
    repo.call(create).await.unwrap();
    repo.call(insert).await.unwrap();
    assert_eq!(repo.read(count).await.unwrap(), 1);
    drop(repo);

    let repo = open(directory.path(), Some(JournalMode::Delete));
    assert_eq!(repo.call(mode).await.unwrap(), "delete");
    assert_eq!(repo.read(count).await.unwrap(), 1);
    assert!(!directory.path().join("floway.db-wal").exists());
}
