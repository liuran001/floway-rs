//! What only this server lets an upstream of Cloudflare do.

use floway_gateway_catalog::UpstreamState;
use floway_upstream_runtime::services::UpstreamRuntimeRepo as _;
use serde_json::{Value, json};

use super::hidden_upstreams::Site;

#[tokio::test]
async fn an_upstream_at_capacity_is_switched_off_and_stays_as_it_was() {
    let site = Site::new().await;
    let made = json!({
        "kind": "cloudflare",
        "name": "Workers AI",
        "hue": 24,
        "enabled": true,
        "config": { "accountId": "account", "apiKey": "a token", "disableAtCapacity": true },
        "manual_models": [{ "upstreamModelId": "@cf/meta/one", "endpoints": { "openaiChatCompletions": {} } }],
    });
    let made = site.admin("POST", "/api/upstreams", made).await;
    let id = made["id"].as_str().unwrap().to_owned();
    let path = format!("/api/upstreams/{id}");
    let state = UpstreamState(site.server.repo.clone());
    let version = async || state.get_by_id(&id).await.unwrap().unwrap().1;

    let before = site.admin("GET", &path, Value::Null).await;
    assert_eq!(before["config"]["disableAtCapacity"], true);
    let seen = version().await;
    assert!(!state.disable(&id, seen + 1).await.unwrap());
    assert!(state.disable(&id, seen).await.unwrap());

    let after = site.admin("GET", &path, Value::Null).await;
    assert_eq!(after["enabled"], false);
    for kept in ["name", "config", "manual_models", "sort_order", "state"] {
        assert_eq!(after[kept], before[kept], "{kept}");
    }
    // Who was late does not switch it off again once it is back on.
    assert!(!state.disable(&id, version().await).await.unwrap());
    let edit = json!({ "enabled": true, "config": { "disableAtCapacity": false } });
    site.admin("PATCH", &path, edit).await;
    assert!(!state.disable(&id, seen).await.unwrap());
    let back = site.admin("GET", &path, Value::Null).await;
    assert_eq!(back["enabled"], true);
    assert_eq!(back["config"].get("disableAtCapacity"), None);
}
