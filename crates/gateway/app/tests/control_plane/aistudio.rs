//! Upstreams of Google AI Studio, which the TypeScript implementation does not
//! have.

use serde_json::{Value, json};

use super::hidden_upstreams::Site;

#[tokio::test]
async fn an_upstream_of_ai_studio_is_kept_without_telling_its_key() {
    let site = Site::new().await;
    let blueprint = site
        .admin("GET", "/api/upstreams/blueprint?kind=aistudio", Value::Null)
        .await;
    assert_eq!(blueprint["config"]["modelsFetch"], json!({ "enabled": true }));

    let body = |config: Value, models: Value| {
        json!({
            "kind": "aistudio",
            "name": "Google",
            "hue": 84,
            "enabled": true,
            "config": config,
            "manual_models": models,
        })
    };
    let models = json!([{
        "upstreamModelId": "gemini-3.8-flash",
        "endpoints": { "geminiGenerateContent": {} },
    }]);
    let config = json!({ "apiKey": "studio-key", "modelsFetch": { "enabled": false } });

    // One that neither lists models nor has any serves nothing.
    let (status, answer) = site
        .ask_admin("POST", "/api/upstreams", body(config.clone(), json!([])))
        .await;
    assert_eq!(status, 400, "{answer}");
    let (status, answer) = site
        .ask_admin(
            "POST",
            "/api/upstreams",
            body(json!({ "modelsFetch": { "enabled": true } }), json!([])),
        )
        .await;
    assert_eq!(status, 400, "{answer}");

    let made = site.admin("POST", "/api/upstreams", body(config, models)).await;
    let path = format!("/api/upstreams/{}", made["id"].as_str().unwrap());
    let listed = site.admin("GET", "/api/upstreams", Value::Null).await;
    let listed = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|one| one["id"] == made["id"])
        .unwrap();
    assert_eq!(listed["kind"], "aistudio");
    assert_eq!(
        listed["config"],
        json!({ "apiKeySet": true, "modelsFetch": { "enabled": false } })
    );

    // An edit that leaves the key out keeps it.
    let edit = json!({ "config": { "modelsFetch": { "enabled": true } }, "manual_models": [] });
    site.admin("PATCH", &path, edit).await;
    let kept = site.admin("GET", &path, Value::Null).await;
    assert_eq!(kept["config"]["modelsFetch"], json!({ "enabled": true }));
    assert!(
        kept["config"]["apiKey"] == "studio-key" || kept["config"]["apiKeySet"] == true,
        "{kept}"
    );
}
