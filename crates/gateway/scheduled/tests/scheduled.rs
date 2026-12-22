//! Repeats the runs of `scripts/golden/scheduled.mts` and compares what they
//! leave with the TypeScript implementation; upstream tasks after
//! `gateway/scheduled/__tests__/upstreams_test.ts`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use floway_gateway_catalog::ModelsRefresher;
use floway_gateway_dial::DialEnvironment;
use floway_gateway_dump::DumpStore;
use floway_gateway_repo::{MigrationSource, Repo, RepoEnv, SqlDatabase, apply_migrations};
use floway_gateway_scheduled::Maintenance;
use floway_http::BoxFuture;
use floway_platform::{FileStore, sha256_hex};
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess, UpstreamRegistry};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::options::UpstreamOptionValues;
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct Vectors {
    tables: BTreeMap<String, String>,
    databases: Vec<Database>,
}

#[derive(Deserialize)]
struct Database {
    setup: Vec<String>,
    runs: Vec<Run>,
}

#[derive(Deserialize)]
struct Run {
    at: i64,
    before: Vec<String>,
    failed: bool,
    left: BTreeMap<String, Vec<String>>,
    files: Vec<String>,
}

struct Env(AtomicI64);

impl RepoEnv for Env {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }

    fn fill_random(&self, buf: &mut [u8]) {
        buf.fill(3);
    }
}

struct Fixture {
    db: SqlDatabase,
    clock: Arc<Env>,
    maintenance: Maintenance,
    files: tempfile::TempDir,
}

impl Fixture {
    async fn new(upstreams: Vec<Arc<dyn Upstream>>) -> Self {
        let db = SqlDatabase::open_in_memory().unwrap();
        let migrate = db.call(|conn| apply_migrations(conn, &MigrationSource::Embedded));
        migrate.await.unwrap();
        let files = tempfile::tempdir().unwrap();
        let clock = Arc::new(Env(AtomicI64::new(1_800_000_000_000)));
        let repo = Repo::new(db.clone(), FileStore::open(files.path()).unwrap(), clock.clone());
        let maintenance = Maintenance {
            dumps: DumpStore::new(repo.clone()),
            refresher: ModelsRefresher {
                registry: UpstreamRegistry::new(upstreams),
                dial: DialEnvironment::new(repo, None),
            },
        };
        Self {
            db,
            clock,
            maintenance,
            files,
        }
    }

    async fn sql(&self, statements: &[String]) {
        let sql = statements.join(";\n");
        self.db.call(move |conn| Ok(conn.execute_batch(&sql)?)).await.unwrap();
    }

    async fn column(&self, query: &str) -> Vec<String> {
        let query = query.to_owned();
        let read = move |conn: &mut rusqlite::Connection| {
            let mut statement = conn.prepare(&query)?;
            let rows = statement.query_map([], |row| {
                Ok(match row.get_ref(0)? {
                    rusqlite::types::ValueRef::Integer(value) => value.to_string(),
                    value => value.as_str()?.to_owned(),
                })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        };
        self.db.call(read).await.unwrap()
    }
}

fn brief(values: Vec<String>) -> Vec<String> {
    if values.len() <= 10 {
        return values;
    }
    vec![values.len().to_string(), sha256_hex(values.join("\n").as_bytes())]
}

fn vectors() -> Vectors {
    let text = match std::env::var("FLOWAY_SCHEDULED_VECTORS") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("scheduled.generated.json").to_owned(),
    };
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn cleans_up_as_typescript_does() {
    let vectors = vectors();
    for (index, database) in vectors.databases.iter().enumerate() {
        let fixture = Fixture::new(Vec::new()).await;
        fixture.sql(&database.setup).await;
        let files = fixture.files.path().join("files");
        std::fs::create_dir_all(&files).unwrap();
        for at in 0..30 {
            std::fs::write(files.join((at * 17).to_string()), "x").unwrap();
        }
        for (at, run) in database.runs.iter().enumerate() {
            let place = format!("database {index}, run {at} after {:?}", run.before);
            fixture.clock.0.store(run.at, Ordering::Relaxed);
            fixture.sql(&run.before).await;
            let outcome = fixture.maintenance.run().await;
            assert_eq!(outcome.is_err(), run.failed, "{place}: {outcome:?}");
            for (name, query) in &vectors.tables {
                let left = brief(fixture.column(query).await);
                assert_eq!(left, run.left[name], "{place}: {name}");
            }
            let names = std::fs::read_dir(&files).unwrap();
            let mut names: Vec<_> = names
                .map(|entry| format!("files/{}", entry.unwrap().file_name().to_str().unwrap()))
                .collect();
            names.sort();
            assert_eq!(brief(names), run.files, "{place}: files");
        }
    }
}

struct Tasked {
    kind: &'static str,
    ran: Arc<Mutex<Vec<String>>>,
}

impl Upstream for Tasked {
    fn kind(&self) -> &'static str {
        self.kind
    }

    fn default_options(&self) -> UpstreamOptionValues {
        UpstreamOptionValues::default()
    }

    fn catalog_mode(&self) -> UpstreamCatalogMode {
        UpstreamCatalogMode::LocalManual
    }

    fn pipelines(&self) -> &UpstreamPipelines {
        unreachable!()
    }

    fn get_models<'c>(
        &'c self,
        _: &'c UpstreamRecord,
        _: &'c [UpstreamModelConfig],
        _: UpstreamAccess,
    ) -> BoxFuture<'c, anyhow::Result<Vec<UpstreamModel>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn run_scheduled_task<'c>(
        &'c self,
        record: &'c UpstreamRecord,
        access: UpstreamAccess,
    ) -> Option<BoxFuture<'c, anyhow::Result<()>>> {
        (self.kind == "custom").then_some(Box::pin(async move {
            anyhow::ensure!(record.config["broken"].is_null(), "quota page is gone");
            let stored = access.repo.get_by_id(&record.id).await?.unwrap();
            let now = access.repo.now_ms();
            access
                .repo
                .save_state(&record.id, Box::new(move |_, _| Ok(Value::from(now))))
                .await?;
            self.ran.lock().unwrap().push(stored.0.id);
            Ok(())
        }))
    }
}

#[tokio::test]
async fn upstreams_do_their_chores_whatever_happens_to_others() {
    let ran = Arc::new(Mutex::new(Vec::new()));
    let upstream = |kind| -> Arc<dyn Upstream> { Arc::new(Tasked { kind, ran: ran.clone() }) };
    let fixture = Fixture::new(vec![upstream("custom"), upstream("azure")]).await;
    let row = |id: &str, kind: &str, enabled: u8, interval: u8, config: &str| {
        format!(
            "INSERT INTO upstreams (id, kind, name, created_at, updated_at, config_json, hue, enabled, usage_refresh_interval_minutes) \
             VALUES ('{id}', '{kind}', '{id}', 'x', 'x', '{config}', 0, {enabled}, {interval})"
        )
    };
    fixture
        .sql(&[
            row("broken", "custom", 1, 5, r#"{"broken":true}"#),
            row("first", "custom", 1, 5, "{}"),
            row("off", "custom", 0, 5, "{}"),
            row("never", "custom", 1, 0, "{}"),
            row("idle", "azure", 1, 5, "{}"),
            row("unknown", "retired", 1, 5, "{}"),
            row("second", "custom", 1, 1, "{}"),
        ])
        .await;
    // The failure is logged and stops neither the others nor the cleanup.
    fixture.maintenance.run().await.unwrap();
    let mut ran = ran.lock().unwrap().clone();
    ran.sort();
    assert_eq!(ran, ["first", "second"]);
    let states = fixture
        .column("SELECT id || ' ' || state_json FROM upstreams WHERE state_json IS NOT NULL ORDER BY 1")
        .await;
    assert_eq!(states, ["first 1800000000000", "second 1800000000000"]);
}
