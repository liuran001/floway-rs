//! The Rust side of `bench/micro/responses-store.mts`, on the items it wrote.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use floway_gateway_repo::migrations::{MigrationSource, apply_migrations};
use floway_gateway_repo::openai_responses::StoredOpenAIResponsesItem;
use floway_gateway_repo::{Repo, SqlDatabase, SystemRepoEnv};
use floway_json::Json;
use floway_platform::FileStore;

const TURNS: usize = 20;
const PER_TURN: usize = 5;
const RUNS: usize = 5;

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

fn main() -> anyhow::Result<()> {
    let dir = PathBuf::from(std::env::args().nth(1).expect("the directory with items.json"));
    let text = std::fs::read_to_string(dir.join("items.json"))?;
    let contents: Vec<Json> = floway_json::parse(&text)?.as_array().expect("a list of items").to_vec();

    let mut conversation = Vec::new();
    let mut steps = [Vec::new(), Vec::new(), Vec::new()];
    for run in 0..RUNS {
        let root = dir.join(format!("rust-{}-{run}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        let db = SqlDatabase::open(&root.join("db.sqlite"))?;
        db.call_blocking(|conn| {
            apply_migrations(conn, &MigrationSource::Embedded)?;
            conn.execute(
                "INSERT INTO api_keys (id, user_id, name, key, created_at, server_secret)
                 VALUES ('k', 1, 'k', 'sk', '2026', ?)",
                ["01".repeat(32)],
            )?;
            Ok(())
        })?;
        let repo = Repo::new(db, FileStore::open(root.join("files"))?, Arc::new(SystemRepoEnv));
        let items: Vec<StoredOpenAIResponsesItem> = contents
            .iter()
            .enumerate()
            .map(|(i, item)| StoredOpenAIResponsesItem {
                id: format!("item_{i}"),
                api_key_id: "k".into(),
                item: item.clone(),
                item_hash: format!("h{i}"),
                refreshed_at: 0,
            })
            .collect();
        let ids: Vec<String> = items.iter().map(|item| item.id.clone()).collect();
        let store = repo.openai_responses_items();
        let start = Instant::now();
        for turn in 0..TURNS {
            let known = turn * PER_TURN;
            let step = Instant::now();
            let earlier = store.lookup_many("k", &ids[..known], 0)?;
            steps[0].push(ms(step));
            let step = Instant::now();
            store.insert_many(&items[known..known + PER_TURN], 0)?;
            steps[1].push(ms(step));
            let step = Instant::now();
            store.refresh_many(&earlier, 0, 0)?;
            steps[2].push(ms(step));
        }
        conversation.push(ms(start));
    }
    println!("rust conversation: {:.1} ms", median(conversation));
    for (name, times) in ["look up", "insert", "refresh"].iter().zip(&steps) {
        println!("  {name}: {:.1} ms", times.iter().sum::<f64>() / RUNS as f64);
    }
    Ok(())
}
