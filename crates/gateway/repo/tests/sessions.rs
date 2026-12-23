//! How often a session in use is written down.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use floway_gateway_repo::{MigrationSource, Repo, RepoEnv, SqlDatabase, apply_migrations};
use floway_platform::FileStore;

const START_MS: i64 = 1_800_000_000_000;

struct Clock(AtomicI64);

impl RepoEnv for Clock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }

    fn fill_random(&self, buf: &mut [u8]) {
        buf.fill(7);
    }
}

#[tokio::test]
async fn the_requests_of_one_minute_write_once() {
    let files = tempfile::tempdir().unwrap();
    let db = SqlDatabase::open_in_memory().unwrap();
    db.call(|conn| apply_migrations(conn, &MigrationSource::Embedded))
        .await
        .unwrap();
    let clock = Arc::new(Clock(AtomicI64::new(START_MS)));
    let repo = Repo::new(db, FileStore::open(files.path()).unwrap(), clock.clone());
    let id = repo.call(|repo| repo.sessions().create(1, None)).await.unwrap().id;

    // The request, and the time the database then has for the session.
    let use_at = async |after_ms: i64| {
        clock.0.store(START_MS + after_ms, Ordering::SeqCst);
        let id = id.clone();
        let session = repo.call(move |repo| repo.sessions().get_by_id_and_touch(&id)).await;
        let stored = repo
            .database()
            .call(|conn| Ok(conn.query_row("SELECT last_seen_at FROM sessions", [], |row| row.get::<_, String>(0))?))
            .await;
        (session.unwrap().unwrap().last_seen_at, stored.unwrap())
    };
    let pair = |seen: &str, stored: &str| (seen.to_owned(), stored.to_owned());

    assert_eq!(
        use_at(59_999).await,
        pair("2027-01-15T08:00:59.999Z", "2027-01-15T08:00:00.000Z")
    );
    assert_eq!(
        use_at(60_000).await,
        pair("2027-01-15T08:01:00.000Z", "2027-01-15T08:01:00.000Z")
    );
    assert_eq!(
        use_at(60_500).await,
        pair("2027-01-15T08:01:00.500Z", "2027-01-15T08:01:00.000Z")
    );
}
