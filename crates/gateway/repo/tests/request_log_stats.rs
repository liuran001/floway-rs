//! Which failed requests are said to have failed because of the client.

use floway_gateway_contracts::request_log::{CLIENT_LEFT_STREAM, CLIENT_LEFT_WEB_SOCKET, RequestLogRecord};
use floway_gateway_repo::request_logs::RequestLogFilter;
use floway_gateway_repo::{MigrationSource, Repo, RepoEnv, SqlDatabase, apply_migrations};
use floway_platform::FileStore;

const NOW_MS: i64 = 1_800_000_000_000;

struct Clock;

impl RepoEnv for Clock {
    fn now_ms(&self) -> i64 {
        NOW_MS
    }

    fn fill_random(&self, buf: &mut [u8]) {
        buf.fill(7);
    }
}

fn log(id: usize, (outcome, status, error): (&str, i64, Option<&str>)) -> RequestLogRecord {
    RequestLogRecord {
        id: id.to_string(),
        started_at: NOW_MS,
        created_at: NOW_MS,
        user_id: 1,
        key_id: "key".into(),
        upstream_id: None,
        method: "POST".into(),
        path: "/v1/chat/completions".into(),
        operation: "chat".into(),
        requested_model: None,
        model: None,
        target_api: None,
        is_stream: false,
        status: Some(status),
        outcome: outcome.into(),
        duration_ms: 1,
        ttft_ms: None,
        tpot_us: None,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cache_write_1h_tokens: 0,
        cost_nanodollars: None,
        cost_usd: None,
        usage_detail: None,
        error_summary: error.map(str::to_owned),
        admin_meta: None,
        has_dump: false,
    }
}

/// The requests, the failures and those of the client among them, with only
/// this one logged.
async fn counts(logged: (&'static str, i64, Option<&'static str>)) -> (i64, i64, i64) {
    let files = tempfile::tempdir().unwrap();
    let db = SqlDatabase::open_in_memory().unwrap();
    db.call(|conn| apply_migrations(conn, &MigrationSource::Embedded))
        .await
        .unwrap();
    let repo = Repo::new(db, FileStore::open(files.path()).unwrap(), std::sync::Arc::new(Clock));
    let stats = repo.call(move |repo| {
        repo.request_logs().insert(&log(0, logged))?;
        repo.request_logs().stats(&RequestLogFilter::default(), None)
    });
    let stats = stats.await.unwrap();
    (stats.total_requests, stats.error_requests, stats.client_error_requests)
}

#[tokio::test]
async fn a_client_that_leaves_or_asks_wrongly_is_told_apart() {
    for logged in [
        ("aborted", 499, Some("Client disconnected")),
        ("failed", 200, Some(CLIENT_LEFT_STREAM)),
        ("failed", 500, Some(CLIENT_LEFT_WEB_SOCKET)),
        ("gateway_error", 404, None),
        ("upstream_error", 400, Some("status_code=400")),
        ("upstream_error", 422, None),
    ] {
        assert_eq!(counts(logged).await, (1, 1, 1), "{logged:?}");
    }
    for logged in [
        ("failed", 200, Some("read ECONNRESET")),
        ("failed", 200, None),
        (
            "failed",
            500,
            Some("responses ws turn failed (stopped=true, source-failed=true)"),
        ),
        ("gateway_error", 500, None),
        ("upstream_error", 401, None),
        ("upstream_error", 404, None),
        ("upstream_error", 429, None),
        ("upstream_error", 502, None),
    ] {
        assert_eq!(counts(logged).await, (1, 1, 0), "{logged:?}");
    }
    assert_eq!(counts(("ok", 200, None)).await, (1, 0, 0));
}
