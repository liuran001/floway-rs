//! Groups of upstreams, which the TypeScript implementation does not have.

use serde_json::{Value, json};

use super::hidden_upstreams::Site;

/// A group of `Plain` and `Secret`, which take `sections` from `Plain`.
async fn group(site: &Site, sections: Value) -> String {
    let [plain, secret] = &site.upstreams;
    let body = json!({
        "name": "Relays",
        "hue": 10,
        "members": [{ "upstreamId": plain }, { "upstreamId": secret }],
        "sections": sections,
        "sourceUpstreamId": plain,
    });
    let group = site.admin("POST", "/api/upstream-groups", body).await;
    group["id"].as_str().unwrap().to_owned()
}

async fn upstream(site: &Site, at: usize) -> Value {
    let path = format!("/api/upstreams/{}", site.upstreams[at]);
    site.admin("GET", &path, Value::Null).await
}

async fn edit(site: &Site, at: usize, body: Value) -> Value {
    let path = format!("/api/upstreams/{}", site.upstreams[at]);
    site.admin("PATCH", &path, body).await
}

#[tokio::test]
async fn rules_speak_of_a_group() {
    let site = Site::new().await;
    let id = group(&site, json!([])).await;
    let scope = json!({ "kind": "upstreamGroup", "upstreamGroupId": id });
    site.allow(json!({ "kind": "upstreams" }), json!({ "Model.Use": false }))
        .await;
    assert_eq!(site.models().await, json!([]));

    site.allow(scope.clone(), json!({ "Model.Use": true })).await;
    let ids = |models: Value| {
        models
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model[0].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(site.models().await), ["chat", "s/chat"]);

    // One upstream may be taken out of it.
    let one = json!({ "kind": "upstream", "upstreamId": site.upstreams[1] });
    site.allow(one, json!({ "Model.Use": false })).await;
    assert_eq!(ids(site.models().await), ["chat"]);

    // And models of it.
    let model = json!({ "kind": "regex", "value": "^chat$" });
    let models = json!({ "kind": "upstreamGroupModel", "upstreamGroupId": id, "model": model });
    site.allow(models, json!({ "Model.Use": false })).await;
    assert_eq!(site.models().await, json!([]));

    let resolved = json!({ "principal": { "kind": "user", "id": 2 }, "scope": scope });
    let resolved = site.admin("POST", "/api/access-resolve", resolved).await;
    assert_eq!(resolved["values"]["Model.Use"], true);
    let permissions = site.admin("GET", "/api/permissions", Value::Null).await;
    assert_eq!(permissions["upstreamGroups"][0]["upstreamIds"], json!(site.upstreams));

    let gone = json!({ "kind": "upstreamGroup", "upstreamGroupId": "ug_none" });
    let record = json!({ "principal": { "kind": "user", "id": 2 }, "scope": gone, "sortOrder": 0, "values": { "Model.Use": true } });
    let (status, _) = site.ask_admin("POST", "/api/access-records", record).await;
    assert_eq!(status, 400);

    // Its rules go with it, its upstreams stay.
    site.admin("DELETE", &format!("/api/upstream-groups/{id}"), Value::Null)
        .await;
    let records = site.admin("GET", "/api/access-records", Value::Null).await;
    let records = records.as_array().unwrap().iter();
    assert!(
        records
            .clone()
            .all(|record| record["scope"].get("upstreamGroupId").is_none())
    );
    assert_eq!(records.count(), 3);
    assert_eq!(upstream(&site, 0).await.get("group"), None);
}

#[tokio::test]
async fn a_shared_part_is_edited_at_any_of_its_upstreams() {
    let site = Site::new().await;
    edit(&site, 1, json!({ "config": { "apiKey": "other" } })).await;
    let id = group(&site, json!(["config", "models"])).await;
    let shared = &upstream(&site, 1).await["group"]["sharedSections"];
    assert_eq!(*shared, json!(["config", "models"]));

    let models = json!([
        { "upstreamModelId": "chat", "endpoints": { "openaiChatCompletions": {} } },
        { "upstreamModelId": "more", "endpoints": { "openaiChatCompletions": {} } },
    ]);
    let body = json!({
        "name": "Renamed",
        "config": { "baseUrl": "https://new.example", "clientProfile": "claude-code" },
        "manual_models": models,
    });
    edit(&site, 0, body).await;
    let other = upstream(&site, 1).await;
    assert_eq!(other["config"]["baseUrl"], "https://new.example");
    assert_eq!(other["config"]["clientProfile"], "claude-code");
    assert_eq!(other["manual_models"].as_array().unwrap().len(), 2);
    // What belongs to the account, or is not shared, stays.
    assert_eq!(other["config"]["apiKey"], "other");
    assert_eq!(other["name"], "Secret");
    assert_eq!(other["model_prefix"]["prefix"], "s/");

    // Unset again, and from the other side.
    edit(&site, 1, json!({ "config": { "clientProfile": null } })).await;
    assert_eq!(upstream(&site, 0).await["config"].get("clientProfile"), None);

    // The key is of one account alone.
    edit(&site, 0, json!({ "config": { "apiKey": "mine" } })).await;
    assert_eq!(upstream(&site, 1).await["config"]["apiKey"], "other");

    let [plain, secret] = &site.upstreams;
    let members = json!([{ "upstreamId": plain }, { "upstreamId": secret, "ownSections": ["config"] }]);
    let path = format!("/api/upstream-groups/{id}");
    site.admin("PATCH", &path, json!({ "members": members })).await;
    edit(
        &site,
        0,
        json!({ "config": { "baseUrl": "https://third.example" }, "disabled_public_model_ids": ["more"] }),
    )
    .await;
    let other = upstream(&site, 1).await;
    assert_eq!(other["config"]["baseUrl"], "https://new.example");
    assert_eq!(other["disabled_public_model_ids"], json!(["more"]));

    // Taking the part again brings the group's.
    let members = json!([{ "upstreamId": plain }, { "upstreamId": secret }]);
    site.admin("PATCH", &path, json!({ "members": members })).await;
    assert_eq!(upstream(&site, 1).await["config"]["baseUrl"], "https://third.example");

    let export = site.admin("GET", "/api/export", Value::Null).await;
    assert_eq!(
        export["data"]["upstreamGroups"][0]["shared"]["config"].get("apiKey"),
        None
    );
    site.admin(
        "POST",
        "/api/import",
        json!({ "version": export["version"], "mode": "replace", "data": export["data"] }),
    )
    .await;
    let groups = site.admin("GET", "/api/upstream-groups", Value::Null).await;
    assert_eq!(groups[0]["sections"], json!(["config", "models"]));
    assert_eq!(groups[0]["members"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn an_upstream_that_joins_takes_what_is_shared() {
    let site = Site::new().await;
    let [plain, secret] = &site.upstreams;
    let body = json!({ "name": "Relays", "hue": 1, "members": [{ "upstreamId": plain }], "sections": ["prefix"], "sourceUpstreamId": plain });
    let group = site.admin("POST", "/api/upstream-groups", body).await;
    let path = |upstream: &str| {
        format!(
            "/api/upstream-groups/{}/members/{upstream}",
            group["id"].as_str().unwrap()
        )
    };
    assert_eq!(upstream(&site, 1).await["model_prefix"]["prefix"], "s/");
    for _ in 0..2 {
        let group = site.admin("PUT", &path(secret), Value::Null).await;
        assert_eq!(group["members"].as_array().unwrap().len(), 2);
    }
    assert_eq!(upstream(&site, 1).await["model_prefix"], Value::Null);
    let (status, _) = site.ask_admin("PUT", &path("up_none"), Value::Null).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn who_may_not_edit_the_others_changes_no_shared_part() {
    let site = Site::new().await;
    group(&site, json!(["config", "models"])).await;
    let [plain, secret] = &site.upstreams;
    let scope = |id: &String| json!({ "kind": "upstream", "upstreamId": id });
    site.allow(scope(plain), json!({ "Upstream.Edit": "full" })).await;
    let path = format!("/api/upstreams/{plain}");
    let body = json!({ "config": { "baseUrl": "https://mine.example" } });
    let (status, _) = site.ask_user("PATCH", &path, body.clone()).await;
    assert_eq!(status, 403);
    assert_eq!(upstream(&site, 0).await["config"]["baseUrl"], "https://up.example");
    let (status, _) = site.ask_user("PATCH", &path, json!({ "name": "Mine" })).await;
    assert_eq!(status, 200);

    site.allow(scope(secret), json!({ "Upstream.Edit": "models" })).await;
    let (status, _) = site.ask_user("PATCH", &path, body).await;
    assert_eq!(status, 403);
    let off = json!({ "disabled_public_model_ids": ["chat"] });
    let (status, _) = site.ask_user("PATCH", &path, off).await;
    assert_eq!(status, 200);
    assert_eq!(upstream(&site, 1).await["disabled_public_model_ids"], json!(["chat"]));
}

#[tokio::test]
async fn a_group_needs_a_source_for_what_it_shares() {
    let site = Site::new().await;
    let [plain, _] = &site.upstreams;
    let body = |source: Value| json!({ "name": "Relays", "hue": 1, "members": [], "sections": ["config"], "sourceUpstreamId": source });
    let (status, _) = site.ask_admin("POST", "/api/upstream-groups", body(json!(plain))).await;
    assert_eq!(status, 400);
    assert_eq!(site.admin("GET", "/api/upstream-groups", Value::Null).await, json!([]));
    group(&site, json!([])).await;
    let (status, answer) = site
        .ask_admin("POST", "/api/upstream-groups", json!({ "name": "relays", "hue": 1 }))
        .await;
    assert_eq!(
        (status, answer["error"].as_str().unwrap().contains("taken")),
        (400, true)
    );
}

#[tokio::test]
async fn a_group_may_take_its_upstreams_at_random() {
    let site = Site::new().await;
    let path = format!("/api/upstream-groups/{}", group(&site, json!([])).await);
    let routing = async || {
        let groups = site.admin("GET", "/api/upstream-groups", Value::Null).await;
        groups[0]["routing"].clone()
    };
    assert_eq!(routing().await, "ordered");
    site.admin("PATCH", &path, json!({ "routing": "random" })).await;
    assert_eq!(routing().await, "random");
    site.admin("PATCH", &path, json!({ "name": "Renamed" })).await;
    assert_eq!(routing().await, "random");
    let (status, _) = site.ask_admin("PATCH", &path, json!({ "routing": "nearest" })).await;
    assert_eq!(status, 400);

    let export = site.admin("GET", "/api/export", Value::Null).await;
    let import = json!({ "version": export["version"], "mode": "replace", "data": export["data"] });
    site.admin("POST", "/api/import", import).await;
    assert_eq!(routing().await, "random");
}

/// What the user's key may reach, asked for with the key itself.
async fn reached(site: &Site, raw_key: &str) -> Vec<Value> {
    let (status, models) = site
        .ask("GET", "/api/models", ("x-api-key", raw_key), Value::Null)
        .await;
    assert_eq!(status, 200, "{models}");
    let models = models["data"].as_array().unwrap().iter();
    models.map(|model| model["id"].clone()).collect()
}

async fn limit(site: &Site, ids: Value) -> Value {
    let path = format!("/api/keys/{}", site.key);
    let (status, key) = site.ask_user("PATCH", &path, json!({ "upstream_ids": ids })).await;
    assert_eq!(status, 200, "{key}");
    key
}

#[tokio::test]
async fn a_key_may_be_limited_to_a_group() {
    let site = Site::new().await;
    let [plain, secret] = &site.upstreams;
    for upstream in &site.upstreams {
        let scope = json!({ "kind": "upstream", "upstreamId": upstream });
        site.allow(scope, json!({ "Upstream.View": true })).await;
    }
    let body = json!({ "name": "Relays", "hue": 10, "members": [{ "upstreamId": plain }], "sections": [] });
    let id = site.admin("POST", "/api/upstream-groups", body).await["id"].clone();
    let path = format!("/api/upstream-groups/{}", id.as_str().unwrap());

    let options = site.get("/api/upstream-options?view=key").await;
    let group = json!({ "id": id, "name": "Relays", "hue": 10 });
    assert_eq!(options[0]["group"], group, "{options}");
    assert_eq!(options[1].get("group"), None, "{options}");

    let key = limit(&site, json!([id])).await;
    assert_eq!(key["upstream_ids"], json!([id]));
    assert_eq!(key["resolved_upstream_ids"], json!([plain]));
    let raw = key["key"].as_str().unwrap();
    assert_eq!(reached(&site, raw).await, ["chat"]);

    // Whoever joins the group is within the limit at once, and who leaves is not.
    let both = json!([{ "upstreamId": plain }, { "upstreamId": secret }]);
    site.admin("PATCH", &path, json!({ "members": both })).await;
    assert_eq!(reached(&site, raw).await, ["chat", "s/chat"]);
    let keys = site.get("/api/keys").await;
    let key = keys
        .as_array()
        .unwrap()
        .iter()
        .find(|key| key["id"] == site.key.as_str());
    assert_eq!(key.unwrap()["resolved_upstream_ids"], json!([plain, secret]));
    site.admin("PATCH", &path, json!({ "members": [{ "upstreamId": secret }] }))
        .await;
    assert_eq!(reached(&site, raw).await, ["s/chat"]);

    // Without any it allows nothing, rather than everything.
    site.admin("PATCH", &path, json!({ "members": [] })).await;
    assert_eq!(reached(&site, raw).await, [] as [&str; 0]);

    // The upstreams of a group are tried where the group is, each once.
    site.admin("PATCH", &path, json!({ "members": both })).await;
    let key = limit(&site, json!([secret, id])).await;
    assert_eq!(key["resolved_upstream_ids"], json!([secret, plain]));
    let single = limit(&site, json!([secret])).await;
    assert_eq!(single.get("resolved_upstream_ids"), None);

    let path_of_key = format!("/api/keys/{}", site.key);
    let unknown = json!({ "upstream_ids": ["ug_none"] });
    let (status, _) = site.ask_user("PATCH", &path_of_key, unknown).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn a_key_limited_to_a_group_outlives_it() {
    let site = Site::new().await;
    let [plain, secret] = &site.upstreams;
    site.see_secret("Upstream.View", true.into()).await;
    let id = group(&site, json!([])).await;
    let key = limit(&site, json!([id])).await;
    let raw = key["key"].as_str().unwrap();
    let limit_of_key = async || {
        let export = site.admin("GET", "/api/export", Value::Null).await;
        let keys = export["data"]["apiKeys"].as_array().unwrap();
        let key = keys.iter().find(|key| key["id"] == site.key.as_str()).unwrap();
        key["upstreamIds"].clone()
    };

    let export = site.admin("GET", "/api/export", Value::Null).await;
    let import = json!({ "version": export["version"], "mode": "replace", "data": export["data"] });
    site.admin("POST", "/api/import", import).await;
    assert_eq!(reached(&site, raw).await, ["chat", "s/chat"]);
    assert_eq!(limit_of_key().await, json!([id]));

    site.admin("DELETE", &format!("/api/upstream-groups/{id}"), Value::Null)
        .await;
    assert_eq!(limit_of_key().await, json!([plain, secret]));
    assert_eq!(reached(&site, raw).await, ["chat", "s/chat"]);
}

fn new_upstream() -> Value {
    json!({
        "kind": "custom",
        "name": "Mine",
        "hue": 40,
        "model_prefix": { "prefix": "m/", "addressable": ["prefixed"], "listed": ["prefixed"] },
        "config": {
            "baseUrl": "https://mine.example",
            "apiKey": "mine",
            "authStyle": "bearer",
            "ingressHeadersRules": [],
            "endpoints": { "openaiChatCompletions": {} },
            "modelsFetch": { "enabled": false, "authStyle": "bearer" },
        },
        "manual_models": [],
    })
}

#[tokio::test]
async fn to_edit_upstreams_is_no_right_to_add_one() {
    let site = Site::new().await;
    let id = group(&site, json!([])).await;
    let scope = json!({ "kind": "upstreamGroup", "upstreamGroupId": id });
    let everywhere = json!({ "Upstream.View": true, "Upstream.Edit": "full" });
    site.allow(scope, everywhere).await;

    let into = format!("/api/upstreams?group={id}");
    for path in ["/api/upstreams", &into] {
        let (status, _) = site.ask_user("POST", path, new_upstream()).await;
        assert_eq!(status, 403, "{path}");
    }
    let blueprint = "/api/upstreams/blueprint?kind=custom";
    assert_eq!(site.ask_user("GET", blueprint, Value::Null).await.0, 403);
    assert_eq!(site.get("/api/upstream-group-options").await, json!([]));

    // Nor to change the group.
    let path = format!("/api/upstream-groups/{id}");
    let (status, _) = site.ask_user("PATCH", &path, json!({ "name": "Mine" })).await;
    assert_eq!(status, 403);
    let path = format!("{path}/members/{}", site.upstreams[0]);
    assert_eq!(site.ask_user("PUT", &path, Value::Null).await.0, 403);
}

#[tokio::test]
async fn upstreams_are_added_to_the_groups_that_allow_it() {
    let site = Site::new().await;
    let id = group(&site, json!(["config", "prefix"])).await;
    let other = site
        .admin("POST", "/api/upstream-groups", json!({ "name": "Other", "hue": 1 }))
        .await["id"]
        .clone();
    let other = other.as_str().unwrap();
    let scope = json!({ "kind": "upstreamGroup", "upstreamGroupId": id });
    site.allow(scope.clone(), json!({ "Upstream.Create": true })).await;

    let options = site.get("/api/upstream-group-options").await;
    assert_eq!(options, json!([{ "id": id, "name": "Relays", "hue": 10 }]));
    assert_eq!(site.get("/auth/me").await["user"]["canViewUpstreams"], true);
    // The form for it names the proxies, but not where they are.
    let proxy = json!({ "name": "Exit", "url": "socks5://user:pass@127.0.0.1:1080" });
    let proxy = site.admin("POST", "/api/proxies", proxy).await;
    let names = site.get(&format!("/api/upstream-group-options/{id}/proxies")).await;
    assert_eq!(names, json!([{ "id": proxy["id"], "name": "Exit" }]));
    let path = format!("/api/upstream-group-options/{other}/proxies");
    assert_eq!(site.ask_user("GET", &path, Value::Null).await.0, 403);
    assert_eq!(site.ask_user("GET", "/api/proxies", Value::Null).await.0, 403);
    let blueprint = site.get("/api/upstreams/blueprint?kind=custom").await;
    assert_eq!(blueprint["kind"], "custom");

    for path in ["/api/upstreams", &format!("/api/upstreams?group={other}")] {
        let (status, _) = site.ask_user("POST", path, new_upstream()).await;
        assert_eq!(status, 403, "{path}");
    }
    let path = format!("/api/upstreams?group={id}");
    let (status, made) = site.ask_user("POST", &path, new_upstream()).await;
    assert_eq!(status, 201, "{made}");
    assert_eq!(made["group"]["id"], id);
    // It has what the group shares, but its own key.
    assert_eq!(made["config"]["baseUrl"], "https://up.example");
    assert_eq!(made["model_prefix"], Value::Null);
    let made = format!("/api/upstreams/{}", made["id"].as_str().unwrap());
    assert_eq!(site.admin("GET", &made, Value::Null).await["config"]["apiKey"], "mine");

    // To add is not to see or to edit, nor to delete.
    assert_eq!(site.ask_user("GET", &made, Value::Null).await.0, 404);
    let name = json!({ "name": "Renamed" });
    assert_eq!(site.ask_user("PATCH", &made, name.clone()).await.0, 404);
    site.admin("DELETE", &made, Value::Null).await;

    // A refused upstream is not left outside the group.
    let count = async || {
        let upstreams = site.admin("GET", "/api/upstreams", Value::Null).await;
        upstreams.as_array().unwrap().len()
    };
    assert_eq!(count().await, 2);
    let (status, _) = site
        .ask_admin("POST", "/api/upstreams?group=ug_none", new_upstream())
        .await;
    assert_eq!((status, count().await), (404, 2));
}

#[tokio::test]
async fn the_right_to_add_upstreams_is_of_groups_alone() {
    let site = Site::new().await;
    let one = json!({ "kind": "upstream", "upstreamId": site.upstreams[0] });
    for scope in [json!({ "kind": "upstreams" }), one] {
        let record = json!({
            "principal": { "kind": "user", "id": 2 },
            "scope": scope,
            "sortOrder": 0,
            "values": { "Upstream.Create": true },
        });
        let (status, _) = site.ask_admin("POST", "/api/access-records", record).await;
        assert_eq!(status, 400);
    }
}
