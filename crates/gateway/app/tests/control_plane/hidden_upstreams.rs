//! What is told of upstreams to those who may use but not see them. The
//! TypeScript implementation names them to everyone who may use them.

use std::sync::atomic::Ordering;

use axum::Router;
use axum::body::{Body, to_bytes};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::Server;

const RANGE: &str = "start=2027-01-15T00&end=2027-01-15T12&bucket=hour&timezone_offset_minutes=0";

pub(super) struct Site {
    pub(super) server: Server,
    router: Router,
    session: String,
    user: Value,
    pub(super) key: String,
    /// `Plain`, which has no prefix, and `Secret`, whose is `s/`.
    pub(super) upstreams: [String; 2],
}

impl Site {
    pub(super) async fn new() -> Self {
        let mut server = Server::new(Vec::new()).await;
        server.world.now.store(1_800_000_000_000, Ordering::Relaxed);
        let env = [("ADMIN_KEY", "secret"), ("RUNTIME_LOCATION", "LOCAL")];
        let router = server.router(&env.map(|(name, value)| (name.to_owned(), value.to_owned())).into());
        let mut site = Self {
            server,
            router,
            session: String::new(),
            user: Value::Null,
            key: String::new(),
            upstreams: Default::default(),
        };
        let prefix = json!({ "prefix": "s/", "addressable": ["prefixed"], "listed": ["prefixed"] });
        for (at, (name, prefix)) in [("Plain", Value::Null), ("Secret", prefix)].into_iter().enumerate() {
            let body = json!({
                "kind": "custom",
                "name": name,
                "hue": 40,
                "enabled": true,
                "model_prefix": prefix,
                "config": {
                    "baseUrl": "https://up.example",
                    "apiKey": "key",
                    "authStyle": "bearer",
                    "ingressHeadersRules": [],
                    "endpoints": { "openaiChatCompletions": {} },
                    "modelsFetch": { "enabled": false, "authStyle": "bearer" },
                },
                "manual_models": [
                    { "upstreamModelId": "chat", "display_name": "Chat", "endpoints": { "openaiChatCompletions": {} } },
                ],
            });
            let upstream = site.admin("POST", "/api/upstreams", body).await;
            site.upstreams[at] = upstream["id"].as_str().unwrap().to_owned();
        }
        let user = json!({ "username": "user", "password": "pass" });
        site.user = site.admin("POST", "/api/users", user.clone()).await["user"]["id"].clone();
        let signed_in = site.send("POST", "/auth/login", ("accept", "*/*"), user).await;
        site.session = signed_in["token"].as_str().unwrap().to_owned();
        site.allow(
            json!({ "kind": "upstreams" }),
            json!({ "Model.Use": true, "Upstream.View": false }),
        )
        .await;
        let key = json!({ "name": "key", "dump_retention_seconds": 3600 });
        let key = site
            .send("POST", "/api/keys", ("x-floway-session", &site.session), key)
            .await;
        site.key = key["id"].as_str().unwrap().to_owned();
        site
    }

    async fn send(&self, method: &str, path: &str, header: (&str, &str), body: Value) -> Value {
        let (status, answer) = self.ask(method, path, header, body).await;
        assert!(status < 300, "{method} {path}: {status} {answer}");
        answer
    }

    pub(super) async fn ask(&self, method: &str, path: &str, header: (&str, &str), body: Value) -> (u16, Value) {
        let request = http::Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header(header.0, header.1)
            .body(Body::from(body.to_string()))
            .unwrap();
        self.request(request).await
    }

    pub(super) async fn request(&self, request: http::Request<Body>) -> (u16, Value) {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    pub(super) async fn ask_admin(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        self.ask(method, path, ("x-floway-admin-key", "secret"), body).await
    }

    pub(super) async fn ask_user(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        self.ask(method, path, ("x-floway-session", &self.session), body).await
    }

    pub(super) async fn admin(&self, method: &str, path: &str, body: Value) -> Value {
        self.send(method, path, ("x-floway-admin-key", "secret"), body).await
    }

    pub(super) async fn get(&self, path: &str) -> Value {
        self.send("GET", path, ("x-floway-session", &self.session), Value::Null)
            .await
    }

    pub(super) async fn allow(&self, scope: Value, values: Value) {
        let record = json!({
            "principal": { "kind": "user", "id": self.user },
            "scope": scope,
            "sortOrder": 0,
            "values": values,
        });
        self.admin("POST", "/api/access-records", record).await;
    }

    pub(super) async fn see_secret(&self, permission: &str, value: Value) {
        let scope = json!({ "kind": "upstream", "upstreamId": self.upstreams[1] });
        self.allow(scope, json!({ permission: value })).await;
    }

    pub(super) async fn models(&self) -> Value {
        let models = self.get("/api/models").await;
        let models = models["data"].as_array().unwrap().iter();
        let seen = models.map(|model| {
            let upstreams = model["upstreams"].as_array().unwrap().iter();
            json!([
                model["id"],
                model["display_name"],
                upstreams.map(|upstream| upstream["name"].clone()).collect::<Vec<_>>(),
                model["hiddenUpstreamIds"],
            ])
        });
        seen.collect()
    }
}

#[tokio::test]
async fn models_do_not_tell_where_they_are_from() {
    let site = Site::new().await;
    let [plain, secret] = &site.upstreams;
    let hidden = json!([["chat", "Chat", [], [plain]], ["s/chat", "s/Chat", [], [secret]]]);
    assert_eq!(site.models().await, hidden);
    let named = json!([
        ["chat", "Chat", ["Plain"], null],
        ["s/chat", "Secret: Chat", ["Secret"], null]
    ]);
    let all = site.admin("GET", "/api/models", Value::Null).await;
    assert_eq!(all["data"][1]["display_name"], named[1][1]);
    assert_eq!(all["data"][1]["upstreams"][0]["name"], "Secret");
    assert_eq!(all["data"][1]["hiddenUpstreamIds"], Value::Null);

    let partly = json!([["chat", "Chat", [], [plain]], named[1]]);
    site.see_secret("Upstream.View", true.into()).await;
    assert_eq!(site.models().await, partly);
    let site = Site::new().await;
    site.see_secret("Upstream.Edit", "models".into()).await;
    assert_eq!(site.models().await[1], named[1]);
}

#[tokio::test]
async fn keys_are_limited_to_upstreams_one_sees() {
    let site = Site::new().await;
    let options = async || {
        let options = site.get("/api/upstream-options?view=key").await;
        let options = options.as_array().unwrap().iter();
        options.map(|option| option["name"].clone()).collect::<Vec<_>>()
    };
    assert!(options().await.is_empty());
    site.see_secret("Upstream.View", true.into()).await;
    assert_eq!(options().await, ["Secret"]);
    let all = site.admin("GET", "/api/upstream-options?view=key", Value::Null).await;
    assert_eq!(all.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn ones_own_usage_does_not_tell_what_served_it() {
    let site = Site::new().await;
    let key = &site.key;
    for (at, upstream) in site.upstreams.iter().enumerate() {
        let requests = at + 1;
        site.server
            .sql(format!(
                "INSERT INTO usage_requests (key_id, model, upstream, hour, requests)
                 VALUES ('{key}', 'chat', '{upstream}', '2027-01-15T05', {requests});
                 INSERT INTO performance_summary
                 (hour, key_id, model, upstream, operation, runtime_location, requests, ttft_samples_ok)
                 VALUES ('2027-01-15T05', '{key}', 'chat', '{upstream}', 'chat', 'LOCAL', {requests}, 0)"
            ))
            .await;
    }
    let usage = format!("/api/token-usage/overview?{RANGE}&format=fixed-buckets&group_by=upstream");
    let performance = format!("/api/performance/overview?{RANGE}&group_by=upstream&format=buckets");
    let percentiles = format!("/api/performance/overview?{RANGE}&group_by=upstream");
    let secret = &site.upstreams[1];

    for path in [&usage, &performance, &percentiles] {
        let told = site.get(path).await;
        assert_eq!(told["upstreams"], json!([]), "{told}");
        let text = told.to_string();
        assert!(!site.upstreams.iter().any(|id| text.contains(id)), "{told}");
        assert!(text.contains(r#""upstreams":["none"]"#), "{told}");
        assert!(text.contains(r#""requests":3"#), "{told}");
        let narrowed = site.get(&format!("{path}&filter_upstream={secret}")).await;
        assert!(!narrowed.to_string().contains(r#""requests":2"#), "{narrowed}");
    }
    site.see_secret("Upstream.View", true.into()).await;
    for path in [&usage, &performance, &percentiles] {
        let told = site.get(path).await;
        assert_eq!(told["upstreams"][0]["name"], "Secret", "{told}");
        assert_eq!(told["upstreams"].as_array().unwrap().len(), 1, "{told}");
        assert!(!told.to_string().contains(&site.upstreams[0]), "{told}");
    }
}

#[tokio::test]
async fn recorded_requests_do_not_tell_what_served_them() {
    let site = Site::new().await;
    let (key, secret) = (&site.key, &site.upstreams[1]);
    let metadata = json!({
        "id": "r", "startedAt": 0, "completedAt": 1, "method": "POST", "path": "/v1/x", "status": 200, "model": null,
        "inputTokens": null, "outputTokens": null, "requestBytes": 0, "responseBytes": 0, "durationMs": 1,
        "error": null,
    });
    site.server
        .sql(format!(
            "INSERT INTO dump_records (key_id, id, created_at, upstream_id, meta_json, request_headers_json)
             VALUES ('{key}', 'r', 1800000000000, '{secret}', '{metadata}', '[]')"
        ))
        .await;
    let base = format!("/api/dump/keys/{key}/records");
    let listed = async |query: &str| site.get(&format!("{base}{query}")).await["records"].clone();
    assert_eq!(listed("").await[0]["upstream"], Value::Null);
    assert_eq!(listed("?q=secret").await, json!([]));
    assert_eq!(site.get(&format!("{base}/r")).await["meta"]["upstream"], Value::Null);
    site.see_secret("Upstream.View", true.into()).await;
    assert_eq!(listed("?q=secret").await[0]["upstream"]["name"], "Secret");
    assert_eq!(
        site.get(&format!("{base}/r")).await["meta"]["upstream"]["name"],
        "Secret"
    );
}

#[tokio::test]
async fn a_limit_counts_only_for_who_sees_what_it_is_about() {
    let site = Site::new().await;
    let [plain, secret] = &site.upstreams;
    let path = format!("/api/keys/{}", site.key);
    let (_, key) = site.ask_user("PATCH", &path, json!({ "upstream_ids": [plain] })).await;
    let raw = key["key"].as_str().unwrap().to_owned();
    let reached = async || {
        let (_, models) = site.ask("GET", "/api/models", ("x-api-key", &raw), Value::Null).await;
        let models = models["data"].as_array().unwrap().iter();
        models.map(|model| model["id"].clone()).collect::<Vec<_>>()
    };
    // Its owner sees no upstream: the limit is neither told nor followed, while
    // the rules on permissions are.
    assert_eq!(key["upstream_ids"], Value::Null);
    assert_eq!(reached().await, ["chat", "s/chat"]);
    // To save the key as it was told keeps the limit, which counts again below.
    let unlimited = json!({ "name": "renamed", "upstream_ids": null });
    site.ask_user("PATCH", &path, unlimited).await;
    site.ask_user("PATCH", &path, json!({ "upstream_ids": null })).await;
    let scope = json!({ "kind": "upstream", "upstreamId": plain });
    site.allow(scope, json!({ "Model.Use": false })).await;
    assert_eq!(reached().await, ["s/chat"]);

    // To see one that may not be used is no choice.
    let scope = json!({ "kind": "upstream", "upstreamId": plain });
    let rule = json!({ "Model.Use": false, "Upstream.View": true });
    site.allow(scope, rule).await;
    assert_eq!(reached().await, ["s/chat"]);

    // As soon as there is a choice, it is as the key states it.
    site.see_secret("Upstream.View", true.into()).await;
    assert_eq!(reached().await, [] as [&str; 0]);
    let keys = site.get("/api/keys").await;
    let shown = keys.as_array().unwrap().iter().find(|shown| shown["id"] == key["id"]);
    assert_eq!(shown.unwrap()["upstream_ids"], json!([plain]));
    let (_, key) = site.ask_user("PATCH", &path, json!({ "upstream_ids": [secret] })).await;
    assert_eq!(key["upstream_ids"], json!([secret]));
    assert_eq!(reached().await, ["s/chat"]);
}
