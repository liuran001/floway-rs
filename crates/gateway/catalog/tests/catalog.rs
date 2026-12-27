//! Lists and resolves over the databases of `scripts/golden/catalog.mts`, and
//! compares with the TypeScript implementation.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use floway_gateway_catalog::{
    AddressableIdEntry, AliasListing, ModelQuery, enumerate_model_candidates, listed_real_models, load_model_listing,
    load_models, merge_aliases_into_models,
};
use floway_gateway_repo::{MigrationSource, Repo, RepoEnv, SqlDatabase, apply_migrations};
use floway_platform::FileStore;
use floway_upstream_shared::endpoints::ModelKind;
use serde::Deserialize;
use serde_json::{Value, json};

/// Draws the numbers the generator gives `Math.random`.
struct Env(AtomicU32);

impl RepoEnv for Env {
    fn now_ms(&self) -> i64 {
        0
    }

    fn fill_random(&self, buf: &mut [u8]) {
        let drawn = self.0.fetch_add(1, Ordering::Relaxed) + 1;
        buf[4..].copy_from_slice(&drawn.wrapping_mul(0x9e37_79b9).to_le_bytes());
    }
}

#[derive(Deserialize)]
struct World {
    setup: Vec<String>,
    listings: Vec<Listing>,
    queries: Vec<Query>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Listing {
    user: i64,
    upstream_ids: Option<Vec<String>>,
    models: Value,
    caller: Value,
    gateway: Value,
    targets: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Query {
    user: i64,
    upstream_ids: Option<Vec<String>>,
    randomize_upstreams: bool,
    model: String,
    kind: ModelKind,
    drawn: u32,
    saw_model: bool,
    candidates: Value,
}

fn surface(entries: &[AddressableIdEntry]) -> Value {
    let entries = entries.iter().map(|entry| {
        let upstreams = entry.upstreams.iter();
        let upstreams = upstreams.map(|it| json!({ "id": it.id, "kind": it.kind, "name": it.name, "hue": it.hue }));
        let contributions = entry.contributions.iter();
        let contributions =
            contributions.map(|it| json!([it.upstream.id, it.model.id, it.model.kind, it.model.display_name]));
        json!({
            "listed": entry.listed,
            "id": entry.model.id,
            "upstreams": upstreams.collect::<Vec<_>>(),
            "contributions": contributions.collect::<Vec<_>>(),
        })
    });
    entries.collect()
}

#[tokio::test]
async fn lists_and_resolves_as_typescript_does() {
    let worlds = match std::env::var("FLOWAY_CATALOG_VECTORS") {
        Ok(path) => std::fs::read_to_string(path).unwrap(),
        Err(_) => include_str!("catalog.generated.json").to_owned(),
    };
    let worlds: Vec<World> = serde_json::from_str(&worlds).unwrap();
    for (at, world) in worlds.into_iter().enumerate() {
        let db = SqlDatabase::open_in_memory().unwrap();
        // The TypeScript implementation names upstreams also to those who may
        // not see them, so all may here.
        let all_see = r#"
            INSERT INTO access_records
            (principal_type, principal_id, scope_json, scope_key, sort_order, values_json, created_at, updated_at)
            SELECT 'user', users.id, json_object('kind', 'upstream', 'upstreamId', upstreams.id),
            json_array('upstream', upstreams.id), 0, json_object('Upstream.View', json('true')), '', ''
            FROM users, upstreams WHERE true ON CONFLICT DO UPDATE
            SET values_json = json_set(values_json, '$."Upstream.View"', json('true'))"#;
        let setup = format!("{};{all_see}", world.setup.join(";\n"));
        db.call(move |conn| {
            apply_migrations(conn, &MigrationSource::Embedded)?;
            Ok(conn.execute_batch(&setup)?)
        })
        .await
        .unwrap();
        let files = tempfile::tempdir().unwrap();
        let env = Arc::new(Env(AtomicU32::new(0)));
        let repo = Repo::new(db, FileStore::open(files.path()).unwrap(), env.clone());
        let compared = repo.call(move |repo| {
            let user = |id| repo.users().get_by_id(id).map(Option::unwrap);
            for (listing_at, listing) in world.listings.iter().enumerate() {
                let label = format!("world {at}, listing {listing_at}");
                let (user, upstream_ids) = (user(listing.user)?, listing.upstream_ids.as_deref());
                let (surfaces, aliases) = load_model_listing(repo, &user, upstream_ids)?;
                assert_eq!(surface(&surfaces.caller), listing.caller, "{label}");
                assert_eq!(surface(&surfaces.gateway), listing.gateway, "{label}");
                let models = load_models(repo, &user, upstream_ids)?;
                let (ours, theirs) = (json!(models), &listing.models);
                for (ours, theirs) in
                    std::iter::zip(ours["data"].as_array().unwrap(), theirs["data"].as_array().unwrap())
                {
                    assert_eq!(ours, theirs, "{label}");
                }
                assert_eq!(ours, *theirs, "{label}");
                let all = AliasListing {
                    aliases: &aliases,
                    gateway: &surfaces.gateway,
                    caller: &surfaces.caller,
                    narrow_targets: false,
                };
                let all = merge_aliases_into_models(listed_real_models(&surfaces.caller), &all)?;
                let targets = all
                    .iter()
                    .map(|model| json!([model.id, model.aliased_from.as_ref().map(|from| &from.targets)]));
                assert_eq!(targets.collect::<Value>(), listing.targets, "{label}");
            }
            for (query_at, query) in world.queries.iter().enumerate() {
                env.0.store(query.drawn, Ordering::Relaxed);
                let found = enumerate_model_candidates(
                    repo,
                    &ModelQuery {
                        subject: &user(query.user)?,
                        upstream_ids: query.upstream_ids.as_deref(),
                        randomize_upstreams: query.randomize_upstreams,
                        model: &query.model,
                        kind: query.kind,
                    },
                )?;
                let candidates = found.candidates.iter().map(|it| {
                    json!({
                        "upstream": {
                            "id": it.upstream.id,
                            "kind": it.upstream.kind,
                            "version": it.upstream.version,
                            "config": it.upstream.config,
                            "proxyFallbackList": it.upstream.proxy_fallback_list,
                        },
                        "model": [it.model.id, it.model.kind, it.model.upstream_model_id, it.model.limits],
                        "rules": it.rules.as_deref(),
                    })
                });
                let label = format!("world {at}, query {query_at}: {} {:?}", query.model, query.kind);
                assert_eq!(candidates.collect::<Value>(), query.candidates, "{label}");
                assert_eq!(found.saw_model, query.saw_model, "{label}");
            }
            Ok(())
        });
        compared.await.unwrap();
    }
}

/// The TypeScript implementation has no groups of upstreams.
#[tokio::test]
async fn a_random_group_shuffles_its_upstreams_in_their_places() {
    let db = SqlDatabase::open_in_memory().unwrap();
    db.call(|conn| {
        apply_migrations(conn, &MigrationSource::Embedded)?;
        for (at, id) in [(0, "a"), (1, "b"), (2, "c"), (3, "d"), (4, "e")] {
            conn.execute(
                "INSERT INTO upstreams (id, kind, name, enabled, sort_order, created_at, updated_at, config_json, hue)
                 VALUES (?1, 'custom', ?1, 1, ?2, '', '', '{}', 0)",
                (id, at),
            )?;
            let model = json!({
                "id": "chat", "upstreamModelId": "chat", "kind": "generation", "display_name": "Chat",
                "endpoints": { "openaiChatCompletions": {} }, "limits": {}, "options": {},
                "opaqueBlobCompatibilityScope": { "bindToUpstream": true },
            });
            conn.execute(
                "INSERT INTO upstream_models (upstream_id, model_id, upstream_model_id, kind, source, disabled, model_json)
                 VALUES (?1, 'chat', 'chat', 'generation', 'auto', 0, ?2)",
                (id, model.to_string()),
            )?;
        }
        Ok(conn.execute_batch(
            "INSERT INTO upstream_groups (id, name, hue, routing, created_at, updated_at)
             VALUES ('random', 'Random', 0, 'random', '', ''), ('ordered', 'Ordered', 0, 'ordered', '', '');
             INSERT INTO upstream_group_members (upstream_id, group_id)
             VALUES ('b', 'random'), ('d', 'random'), ('e', 'random'), ('a', 'ordered'), ('c', 'ordered');",
        )?)
    })
    .await
    .unwrap();
    let files = tempfile::tempdir().unwrap();
    let env = Arc::new(Env(AtomicU32::new(0)));
    let repo = Repo::new(db, FileStore::open(files.path()).unwrap(), env);
    let orders = repo.call(|repo| {
        let subject = repo.users().get_by_id(1)?.unwrap();
        let mut orders = std::collections::BTreeSet::new();
        for _ in 0..200 {
            let query = ModelQuery {
                subject: &subject,
                upstream_ids: None,
                randomize_upstreams: false,
                model: "chat",
                kind: ModelKind::Generation,
            };
            let found = enumerate_model_candidates(repo, &query)?;
            orders.insert(
                found
                    .candidates
                    .iter()
                    .map(|it| it.upstream.id.clone())
                    .collect::<String>(),
            );
        }
        Ok(orders)
    });
    let orders = orders.await.unwrap();
    // The others keep their places, and each upstream of the group comes first
    // at times.
    assert!(
        orders
            .iter()
            .all(|order| order.len() == 5 && &order[..1] == "a" && &order[2..3] == "c")
    );
    let first: std::collections::BTreeSet<_> = orders.iter().map(|order| &order[1..2]).collect();
    assert_eq!(Vec::from_iter(first), ["b", "d", "e"]);
}
