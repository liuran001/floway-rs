//! Port of `platforms/node/__tests__/sqlite-image-cache-store_test.ts`.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use floway_gateway_repo::{MigrationSource, Repo, RepoEnv, SqlDatabase, apply_migrations};
use floway_platform::FileStore;

const HOUR_MS: i64 = 60 * 60 * 1000;
const START_MS: i64 = 1_800_000_000_000;

struct Clock(AtomicI64);

impl RepoEnv for Clock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }

    fn fill_random(&self, buf: &mut [u8]) {
        buf.fill(0);
    }
}

async fn open() -> (Repo, Arc<Clock>, tempfile::TempDir) {
    let files = tempfile::tempdir().unwrap();
    let db = SqlDatabase::open_in_memory().unwrap();
    db.call(|conn| apply_migrations(conn, &MigrationSource::Embedded))
        .await
        .unwrap();
    let clock = Arc::new(Clock(AtomicI64::new(START_MS)));
    (
        Repo::new(db, FileStore::open(files.path()).unwrap(), clock.clone()),
        clock,
        files,
    )
}

async fn get(repo: &Repo, key: &'static str) -> Option<Vec<u8>> {
    repo.call(move |repo| repo.image_cache().get(key)).await.unwrap()
}

async fn put(repo: &Repo, key: &'static str, value: &'static [u8]) {
    repo.call(move |repo| repo.image_cache().put(key, value)).await.unwrap();
}

#[tokio::test]
async fn a_hit_extends_the_life_of_an_aged_entry_only() {
    let (repo, clock, _files) = open().await;
    put(&repo, "young", &[7]).await;
    put(&repo, "aged", &[9]).await;

    clock.0.store(START_MS + 18 * HOUR_MS - 1, Ordering::SeqCst);
    assert_eq!(get(&repo, "young").await, Some(vec![7]));
    clock.0.store(START_MS + 18 * HOUR_MS, Ordering::SeqCst);
    assert_eq!(get(&repo, "aged").await, Some(vec![9]));

    clock.0.store(START_MS + 24 * HOUR_MS, Ordering::SeqCst);
    assert_eq!(get(&repo, "young").await, None);
    clock.0.store(START_MS + 42 * HOUR_MS - 1, Ordering::SeqCst);
    repo.call(|repo| repo.image_cache().sweep_expired(repo.now_ms()))
        .await
        .unwrap();
    assert_eq!(get(&repo, "aged").await, Some(vec![9]));
}

#[tokio::test]
async fn a_sweep_drops_what_expires_now_and_a_put_replaces() {
    let (repo, clock, _files) = open().await;
    put(&repo, "stale", &[1]).await;
    put(&repo, "fresh", &[2]).await;
    clock.0.store(START_MS + HOUR_MS, Ordering::SeqCst);
    put(&repo, "fresh", &[3]).await;

    let expiry = START_MS + 24 * HOUR_MS;
    repo.call(move |repo| repo.image_cache().sweep_expired(expiry))
        .await
        .unwrap();
    assert_eq!(get(&repo, "stale").await, None);
    assert_eq!(get(&repo, "fresh").await, Some(vec![3]));
}
