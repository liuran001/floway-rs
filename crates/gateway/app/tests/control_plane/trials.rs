//! Trials of models, which the TypeScript implementation does not have.

use std::sync::atomic::Ordering;

use axum::Router;
use axum::body::{Body, to_bytes};
use floway_gateway_repo::Ctx;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::{Answer, Exchange, Sent, Server};

struct Site {
    server: Server,
    router: Router,
    upstream: String,
}

fn model(id: &str, endpoint: &str) -> Value {
    json!({ "upstreamModelId": id, "endpoints": { endpoint: {} } })
}

impl Site {
    async fn new() -> Self {
        let mut server = Server::new(Vec::new()).await;
        server.world.now.store(1_800_000_000_000, Ordering::Relaxed);
        let env = [("ADMIN_KEY", "secret"), ("RUNTIME_LOCATION", "LOCAL")];
        let router = server.router(&env.map(|(name, value)| (name.to_owned(), value.to_owned())).into());
        let mut site = Self {
            server,
            router,
            upstream: String::new(),
        };
        let mut rerank = model("ranker", "rerank");
        rerank["kind"] = "rerank".into();
        rerank["rerankTarget"] = json!({ "protocol": "cohere-v2" });
        let mut embedding = model("embedder", "openaiEmbeddings");
        embedding["kind"] = "embedding".into();
        let mut transcription = model("listener", "openaiAudioTranscriptions");
        transcription["kind"] = "transcription".into();
        let body = json!({
            "kind": "custom",
            "name": "Up",
            "hue": 40,
            "enabled": false,
            "config": {
                "baseUrl": "https://up.example",
                "apiKey": "key",
                "authStyle": "bearer",
                "ingressHeadersRules": [],
                "endpoints": { "openaiChatCompletions": {} },
                "modelsFetch": { "enabled": false, "authStyle": "bearer" },
            },
            "disabled_public_model_ids": ["chat"],
            "manual_models": [
                model("chat", "openaiChatCompletions"),
                model("claude", "anthropicMessages"),
                model("painter", "openaiImagesGenerations"),
                model("retoucher", "openaiImagesEdits"),
                embedding,
                rerank,
                transcription,
            ],
        });
        let (status, created) = site.send("POST", "/api/upstreams", body).await;
        assert_eq!(status, 201, "{created}");
        site.upstream = created["id"].as_str().unwrap().to_owned();
        site
    }

    async fn send(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let request = http::Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("x-floway-admin-key", "secret")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// What is told of a model when the upstream answers so.
    async fn trial(&self, model: &str, kind: &str, path: &str, answer: Answer) -> Value {
        self.server.outside.script.lock().unwrap().push_back(Exchange {
            sent: Sent {
                url: format!("up.example:443 -> https://up.example:443{path}"),
                method: "POST".to_owned(),
                ..Sent::default()
            },
            answer,
        });
        let path = format!("/api/upstreams/{}/trial", self.upstream);
        let (status, mut trial) = self.send("POST", &path, json!({ "model": model, "kind": kind })).await;
        assert_eq!(status, 200, "{trial}");
        assert!(trial.as_object_mut().unwrap().remove("durationMs").unwrap().is_u64());
        assert!(
            self.server.outside.script.lock().unwrap().is_empty(),
            "{trial} {:?}",
            self.server.outside.differences
        );
        trial
    }

    /// The last request that an upstream was sent.
    fn sent(&self) -> String {
        self.server.outside.differences.lock().unwrap().pop().unwrap()
    }
}

fn answer(status: u16, content_type: &str, body: &str) -> Answer {
    Answer {
        status: Some(status),
        headers: vec![("content-type".to_owned(), content_type.to_owned())],
        body: Some(body.to_owned()),
        ..Answer::default()
    }
}

fn events(events: &[Value]) -> Answer {
    let lines: String = events.iter().map(|event| format!("data: {event}\n\n")).collect();
    answer(200, "text/event-stream", &(lines + "data: [DONE]\n\n"))
}

fn delta(delta: Value) -> Value {
    json!({
        "id": "1",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "chat",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": null }],
    })
}

#[tokio::test]
async fn chats_are_alive_when_they_say_something() {
    let site = Site::new().await;
    let chat = |answer| site.trial("chat", "generation", "/v1/chat/completions", answer);

    let said = chat(events(&[
        delta(json!({ "role": "assistant", "content": "" })),
        delta(json!({ "content": "OK" })),
    ]));
    assert_eq!(said.await, json!({ "ok": true, "status": 200, "error": null }));
    let sent = site.sent();
    assert!(sent.contains("Reply with OK.") && sent.contains("Bearer key"), "{sent}");

    let silent = chat(events(&[delta(json!({ "role": "assistant", "content": "" }))])).await;
    assert_eq!(
        silent,
        json!({ "ok": false, "status": 200, "error": "The response ended without any output." })
    );

    let refused = chat(answer(
        401,
        "application/json",
        r#"{"error":{"message":"bad key","type":"auth"}}"#,
    ));
    assert_eq!(refused.await, json!({ "ok": false, "status": 401, "error": "bad key" }));

    let broken = chat(events(&[json!({ "error": { "message": "overloaded" } })])).await;
    assert_eq!(broken["ok"], false);
    assert_eq!(broken["error"], "overloaded");

    let unreachable = Answer {
        fails: Some("connection refused".to_owned()),
        ..Answer::default()
    };
    assert_eq!(
        chat(unreachable).await,
        json!({ "ok": false, "status": null, "error": "connection refused" })
    );

    let page = chat(answer(503, "text/html", "<h1>down</h1>")).await;
    assert_eq!(page, json!({ "ok": false, "status": 503, "error": "<h1>down</h1>" }));
}

#[tokio::test]
async fn models_are_asked_for_what_they_do() {
    let site = Site::new().await;
    let alive = json!({ "ok": true, "status": 200, "error": null });

    let messages = [
        json!({ "type": "message_start", "message": { "id": "m", "type": "message", "role": "assistant", "model": "claude", "content": [], "stop_reason": null, "stop_sequence": null, "usage": { "input_tokens": 1, "output_tokens": 1 } } }),
        json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "OK" } }),
    ];
    let messages: String = messages
        .iter()
        .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
        .collect();
    let messages = answer(200, "text/event-stream", &messages);
    let trial = site.trial("claude", "generation", "/v1/messages", messages).await;
    assert_eq!(trial, alive);

    let vectors = r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.5]}],"model":"embedder","usage":{"prompt_tokens":1,"total_tokens":1}}"#;
    let vectors = answer(200, "application/json", vectors);
    let trial = site.trial("embedder", "embedding", "/v1/embeddings", vectors).await;
    assert_eq!(trial, alive);

    let ranks =
        r#"{"id":"r","results":[{"index":0,"relevance_score":0.9}],"meta":{"billed_units":{"search_units":1}}}"#;
    let ranks = answer(200, "application/json", ranks);
    let trial = site.trial("ranker", "rerank", "/v2/rerank", ranks).await;
    assert_eq!(trial, alive);

    let image = answer(200, "application/json", r#"{"created":1,"data":[{"b64_json":"AA=="}]}"#);
    let trial = site
        .trial("painter", "generation", "/v1/images/generations", image)
        .await;
    assert_eq!(trial, alive);

    let silence = answer(200, "application/json", r#"{"text":""}"#);
    let trial = site
        .trial("listener", "transcription", "/v1/audio/transcriptions", silence)
        .await;
    assert_eq!(trial, alive);
}

#[tokio::test]
async fn a_status_of_success_alone_is_no_life() {
    let site = Site::new().await;
    for (model, kind, path, content_type, body, text) in [
        (
            "embedder",
            "embedding",
            "/v1/embeddings",
            "application/json",
            r#"{"error":{"message":"no quota"}}"#,
            "no quota",
        ),
        (
            "painter",
            "generation",
            "/v1/images/generations",
            "application/json",
            r#"{"data":[]}"#,
            r#"{"data":[]}"#,
        ),
        (
            "listener",
            "transcription",
            "/v1/audio/transcriptions",
            "text/html",
            "<h1>Sign in</h1>",
            "<h1>Sign in</h1>",
        ),
    ] {
        let trial = site.trial(model, kind, path, answer(200, content_type, body)).await;
        let error = format!("The response has no output: {text}");
        assert_eq!(trial, json!({ "ok": false, "status": 200, "error": error }));
    }
}

#[tokio::test]
async fn trials_leave_no_record() {
    let site = Site::new().await;
    let said = events(&[delta(json!({ "content": "OK" }))]);
    site.trial("chat", "generation", "/v1/chat/completions", said).await;
    let count = |repo: Ctx<'_>| {
        let tables = [
            "usage",
            "usage_requests",
            "performance_summary",
            "request_logs",
            "dump_records",
        ];
        let counts = tables.map(|table| {
            let count = format!("SELECT COUNT(*) FROM {table}");
            repo.conn.query_row(&count, [], |row| row.get::<_, i64>(0)).unwrap()
        });
        Ok(counts)
    };
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(site.server.repo.call(count).await.unwrap(), [0; 5]);
}

#[tokio::test]
async fn lists_what_can_be_tried() {
    let site = Site::new().await;
    let (status, upstreams) = site.send("GET", "/api/upstreams/trial-models", Value::Null).await;
    assert_eq!(status, 200);
    let [upstream] = &upstreams.as_array().unwrap()[..] else {
        panic!("{upstreams}")
    };
    assert_eq!((&upstream["name"], &upstream["enabled"]), (&"Up".into(), &false.into()));
    let models: Vec<_> = upstream["models"].as_array().unwrap().iter().collect();
    let told: Vec<_> = models
        .iter()
        .map(|model| {
            (
                model["id"].as_str().unwrap(),
                model["trial"].as_str(),
                model["enabled"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        told,
        [
            ("embedder", Some("embedding"), true),
            ("chat", Some("chat"), false),
            ("claude", Some("chat"), true),
            ("painter", Some("image"), true),
            ("retoucher", None, true),
            ("ranker", Some("rerank"), true),
            ("listener", Some("transcription"), true),
        ]
    );

    // The first that is enabled and chats, until others are asked for.
    let representative = async || {
        let (_, upstreams) = site.send("GET", "/api/upstreams/trial-models", Value::Null).await;
        let upstream = &upstreams[0];
        upstream["models"][upstream["representative"].as_u64().unwrap() as usize]["id"].clone()
    };
    assert_eq!(representative().await, "claude");
    let asked = |model: &str, hour: &str, requests: i64| {
        let sql = format!(
            "INSERT INTO usage_requests (key_id, model, upstream, hour, requests)
             VALUES ('key', '{model}', '{}', '{hour}', {requests})",
            site.upstream
        );
        site.server.sql(sql)
    };
    asked("ranker", "2027-01-15T07", 2).await;
    assert_eq!(representative().await, "ranker");
    // Neither an image nor a disabled model stands for it, nor what was asked long ago.
    asked("painter", "2027-01-15T07", 9).await;
    asked("chat", "2027-01-15T07", 9).await;
    asked("claude", "2027-01-08T07", 9).await;
    assert_eq!(representative().await, "ranker");
    asked("claude", "2027-01-08T08", 9).await;
    assert_eq!(representative().await, "claude");

    let path = format!("/api/upstreams/{}/trial", site.upstream);
    let retouch = json!({ "model": "retoucher", "kind": "generation" });
    assert_eq!(site.send("POST", &path, retouch).await.0, 400);
    let unknown = json!({ "model": "chat", "kind": "embedding" });
    assert_eq!(site.send("POST", &path, unknown.clone()).await.0, 404);
    assert_eq!(site.send("POST", "/api/upstreams/nobody/trial", unknown).await.0, 404);
}
