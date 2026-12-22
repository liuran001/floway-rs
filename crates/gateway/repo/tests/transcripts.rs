//! Replays `scripts/golden/repo.mts` transcripts: every scenario runs on a
//! freshly migrated in-memory database with the same frozen clock and random
//! stream as the TypeScript `SqlRepo` run, and must produce the same results,
//! the same error messages, and the same rows in every table.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use floway_gateway_repo::migrations::{MigrationSource, apply_migrations};
use floway_gateway_repo::{Repo, RepoEnv, SqlDatabase};
use floway_platform::FileStore;
use rusqlite::Connection;
use rusqlite::backup::Backup;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

mod dispatch;
mod items;

const TRANSCRIPTS: &str = include_str!("repo.generated.json");

/// The generator's clock and entropy: byte i of a scenario's random stream is
/// `i & 0xff`; the clock moves only when a step says so.
pub struct ScriptedEnv {
    now: AtomicI64,
    counter: AtomicU64,
}

impl RepoEnv for ScriptedEnv {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }

    fn fill_random(&self, buf: &mut [u8]) {
        for byte in buf {
            *byte = (self.counter.fetch_add(1, Ordering::SeqCst) & 0xff) as u8;
        }
    }
}

pub fn arg<T: DeserializeOwned>(args: &[Value], index: usize) -> T {
    let value = args.get(index).cloned().unwrap_or(Value::Null);
    serde_json::from_value(value.clone()).unwrap_or_else(|e| panic!("argument {index} {value}: {e}"))
}

pub fn opt_arg<T: DeserializeOwned>(args: &[Value], index: usize) -> Option<T> {
    args.get(index).map(|_| arg(args, index))
}

pub fn out<T: Serialize>(value: T) -> anyhow::Result<Value> {
    Ok(serde_json::to_value(value)?)
}

fn open() -> SqlDatabase {
    SqlDatabase::open_in_memory().unwrap()
}

/// The migrated database every scenario starts from. Migrating takes a few
/// hundred milliseconds in a debug build, copying the result almost nothing.
fn migrated(baseline: &[String]) -> Connection {
    let mut conn = open().into_connection();
    apply_migrations(&mut conn, &MigrationSource::Embedded).unwrap();
    for sql in baseline {
        conn.execute_batch(sql).unwrap();
    }
    conn
}

fn copy_of(template: &Connection) -> SqlDatabase {
    let copy = open();
    copy.call_blocking(|conn| Ok(Backup::new(template, conn)?.run_to_completion(i32::MAX, Duration::ZERO, None)?))
        .unwrap();
    copy
}

fn dump(conn: &Connection, volatile: &BTreeMap<String, Vec<String>>) -> BTreeMap<String, Vec<Vec<String>>> {
    let payload = |table: &str, column: &str| table == "responses_items" && column == "payload_json";
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_schema WHERE type = 'table'
               AND (name NOT LIKE 'sqlite_%' OR name = 'sqlite_sequence') AND name <> '_migrations'
             ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut out = BTreeMap::new();
    for name in tables {
        let cols: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info(?) ORDER BY cid")
            .unwrap()
            .query_map([&name], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let volatile = volatile.get(&name).cloned().unwrap_or_default();
        let select = cols
            .iter()
            .map(|c| {
                if volatile.contains(c) {
                    format!("CASE WHEN \"{c}\" IS NULL THEN 'NULL' ELSE '<volatile>' END")
                } else {
                    format!("quote(\"{c}\")")
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let order = (1..=cols.len()).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
        let rows: Vec<Vec<String>> = conn
            .prepare(&format!("SELECT {select} FROM \"{name}\" ORDER BY {order}"))
            .unwrap()
            .query_map([], |row| {
                let literal = |i: usize| {
                    let literal: String = row.get(i)?;
                    Ok(items::mask_keys(&if payload(&name, &cols[i]) {
                        items::unpack_payload(&literal)
                    } else {
                        literal
                    }))
                };
                (0..cols.len()).map(literal).collect()
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        if !rows.is_empty() {
            out.insert(name, rows);
        }
    }
    out
}

fn replay(
    transcript: &Value,
    start_ms: i64,
    template: &Connection,
    volatile: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    let mut failures = Vec::new();
    let name = transcript["name"].as_str().unwrap();
    let db = copy_of(template);
    let env = Arc::new(ScriptedEnv {
        now: AtomicI64::new(start_ms),
        counter: AtomicU64::new(0),
    });
    let root = tempfile::tempdir().unwrap();
    let repo = Repo::new(db.clone(), FileStore::open(root.path()).unwrap(), env.clone());
    let exec = |sql: &Value| db.call_blocking(|conn| Ok(conn.execute_batch(sql.as_str().unwrap())?));
    for sql in transcript["setup"].as_array().unwrap() {
        exec(sql).unwrap();
    }
    for (i, step) in transcript["steps"].as_array().unwrap().iter().enumerate() {
        env.now.store(step["at"].as_i64().unwrap(), Ordering::SeqCst);
        let call = step["call"].as_str().unwrap();
        let args = step["args"].as_array().unwrap();
        let outcome = if call == "$sql" {
            exec(&args[0]).map(|()| Value::Null)
        } else if let Some(outcome) = items::dispatch(&repo, call, args) {
            outcome
        } else {
            repo.call_blocking(|ctx| dispatch::dispatch(ctx, call, args))
        };
        let actual = match outcome {
            Ok(value) => json!({ "result": value }),
            Err(error) => json!({ "error": error.to_string() }),
        };
        let mut expected = match step.get("error") {
            Some(error) => json!({ "error": error }),
            None => json!({ "result": step["result"] }),
        };
        // Only the expected side: Rust must already print numbers as JS
        // does. Compared as text, since `Value` equality ignores key order
        // and key order is part of what JS callers see.
        floway_json::normalize_as_js_numbers(&mut expected);
        // Typed model rows have the member order of their type.
        let is_same = if call.starts_with("upstreamModels.") {
            actual == expected
        } else {
            let [actual, expected] = [&actual, &expected].map(Value::to_string);
            actual == expected
        };
        if !is_same {
            failures.push(format!(
                "{name} step {i} {call}:\n  expected {expected}\n  actual   {actual}"
            ));
        }
    }
    let expected: BTreeMap<String, Vec<Vec<String>>> = serde_json::from_value(transcript["tables"].clone()).unwrap();
    let actual = db.call_blocking(|conn| Ok(dump(conn, volatile))).unwrap();
    for table in expected
        .keys()
        .chain(actual.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        if expected.get(table) != actual.get(table) {
            failures.push(format!(
                "{name} table {table}:\n  expected {:?}\n  actual   {:?}",
                expected.get(table),
                actual.get(table)
            ));
        }
    }
    let (expected, actual) = (transcript["files"].to_string(), items::dump_files(&repo).to_string());
    if expected != actual {
        failures.push(format!("{name} files:\n  expected {expected}\n  actual   {actual}"));
    }
    failures
}

#[test]
fn rust_repo_replays_typescript_transcripts() {
    let golden: Value = serde_json::from_str(TRANSCRIPTS).unwrap();
    let start_ms = golden["startMs"].as_i64().unwrap();
    let baseline: Vec<String> = serde_json::from_value(golden["baseline"].clone()).unwrap();
    let volatile: BTreeMap<String, Vec<String>> = serde_json::from_value(golden["volatile"].clone()).unwrap();
    let transcripts = golden["transcripts"].as_array().unwrap();
    let template = migrated(&baseline);
    let failures: Vec<String> = transcripts
        .iter()
        .flat_map(|transcript| replay(transcript, start_ms, &template, &volatile))
        .collect();
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(transcripts.len(), 64);
}
