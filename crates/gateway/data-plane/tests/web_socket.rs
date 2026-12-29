//! What clients of the Responses WebSocket get of slow upstreams and when they
//! interrupt a response, after
//! `pipelines/chat/openai-responses/websocket/index_test.ts` of
//! `gateway/data-plane`.

mod support;

use std::time::Duration;

use axum::body::Body;
use floway_gateway_contracts::request_log::CLIENT_LEFT_WEB_SOCKET;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use support::{Answer, Connection, Sent, Server};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

/// With an upstream that says `interrupted` to interrupts.
async fn server(interrupted: Option<&str>) -> Server {
    let config = json!({ "baseUrl": "https://u.example", "interrupted": interrupted });
    let setup = r#"
        INSERT INTO api_keys (id, user_id, name, key, created_at, server_secret)
        VALUES ('k', 1, 'k', 'sk', '2026', '0101010101010101010101010101010101010101010101010101010101010101');
        INSERT INTO upstreams (id, kind, name, created_at, updated_at, config_json, proxy_fallback_list_json, hue)
        VALUES ('u', 'custom', 'U', 'x', 'x', 'CONFIG', '[{"id":"direct_fetch"}]', 0);
        INSERT INTO upstream_models (upstream_id, model_id, upstream_model_id, kind, source, model_json)
        VALUES ('u', 'm', 'm', 'generation', 'auto',
            '{"id":"m","upstreamModelId":"m","kind":"generation","limits":{},"endpoints":{"openaiResponses":{}},"opaqueBlobCompatibilityScope":{"bindToUpstream":true},"options":{}}');
    "#;
    Server::new(setup.replace("CONFIG", &config.to_string())).await
}

/// What of a response are messages. Floway adds what it needs to find the
/// upstream again.
fn messages(items: &Value) -> Vec<&Value> {
    let items = items.as_array().unwrap().iter();
    items.filter(|item| item["type"] == "message").collect()
}

fn begun(kind: &str) -> Value {
    json!({ "type": kind, "response": { "id": "up", "object": "response", "model": "m-up", "status": "in_progress", "output": [] } })
}

fn created() -> Value {
    begun("response.created")
}

fn message(id: &str, text: &str) -> Value {
    json!({ "type": "message", "id": id, "role": "assistant", "status": "completed", "content": [{ "type": "output_text", "text": text, "annotations": [] }] })
}

fn added(index: u64, id: &str) -> Value {
    json!({ "type": "response.output_item.added", "output_index": index, "item": { "type": "message", "id": id, "role": "assistant", "status": "in_progress", "content": [] } })
}

fn done(index: u64, id: &str) -> Value {
    json!({ "type": "response.output_item.done", "output_index": index, "item": message(id, "kept") })
}

fn completed() -> Value {
    json!({ "type": "response.completed", "response": { "id": "up", "object": "response", "model": "m-up", "status": "completed", "output": [message("a", "kept")], "usage": { "input_tokens": 1, "output_tokens": 1, "total_tokens": 2 } } })
}

/// The upstream answers the next request with `events`, `wait` seconds apart.
fn script(server: &Server, wait: u64, events: &[Value]) {
    let chunk = |(at, event): (usize, &Value)| {
        let (kind, mut event) = (event["type"].as_str().unwrap(), event.clone());
        event["sequence_number"] = json!(at);
        floway_json::encode_base64(format!("event: {kind}\ndata: {event}\n\n").as_bytes())
    };
    let answer = Answer {
        headers: vec![("content-type".into(), "text/event-stream".into())],
        chunks: Some(events.iter().enumerate().map(chunk).collect()),
        waits: (0, wait),
        ..Answer::default()
    };
    let mut answers = server.script.answers.lock().unwrap();
    answers.push_back((Sent::default(), answer));
}

async fn connect(server: &Server) -> Connection {
    let request = http::Request::get("/v1/responses")
        .header("host", "floway.example")
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("authorization", "Bearer sk");
    let (response, socket) = server.connect(request.body(Body::empty()).unwrap()).await;
    assert_eq!(response.headers()["x-reasoning-included"], "true");
    socket.unwrap()
}

async fn send(socket: &mut Connection, message: Value) {
    socket.send(Message::text(message.to_string())).await.unwrap();
}

async fn create(socket: &mut Connection) {
    send(
        socket,
        json!({ "type": "response.create", "model": "m", "input": "hi", "store": false, "event_id": "e" }),
    )
    .await;
}

async fn interrupt(socket: &mut Connection, id: &Value) {
    let message =
        json!({ "type": "response.interrupt", "response_id": id, "mode": "discard_partial_items", "event_id": "i" });
    send(socket, message).await;
}

async fn next(socket: &mut Connection) -> Value {
    let message = socket.next().await.unwrap().unwrap();
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

/// Nothing more comes for a minute.
async fn is_silent(socket: &mut Connection) -> bool {
    let next = tokio::time::timeout(Duration::from_secs(60), socket.next()).await;
    next.is_err()
}

/// Outcome, status and error of the requests that were logged.
async fn logs(server: &Server) -> Value {
    server.settle().await;
    let read = server.repo.call(|repo| {
        repo.all("SELECT outcome, status, error_summary FROM request_logs", [], |row| {
            let (outcome, status) = (row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?);
            Ok(json!([outcome, status, row.get::<_, Option<String>>(2)?]))
        })
    });
    Value::Array(read.await.unwrap())
}

#[tokio::test(start_paused = true)]
async fn a_silent_response_is_kept_alive_once_it_began() {
    let server = server(None).await;
    let events = [
        created(),
        begun("response.in_progress"),
        added(0, "a"),
        done(0, "a"),
        completed(),
    ];
    script(&server, 20, &events);
    let mut socket = connect(&server).await;
    let started = Instant::now();
    create(&mut socket).await;
    let mut received = Vec::new();
    loop {
        let event = next(&mut socket).await;
        let kind = event["type"].as_str().unwrap().to_owned();
        assert_eq!(
            (&event["sequence_number"], &event["event_id"]),
            (&json!(received.len()), &json!("e"))
        );
        received.push((started.elapsed().as_secs(), kind));
        if received.last().unwrap().1 == "response.completed" {
            break;
        }
    }
    let expected = [
        (20, "response.created"),
        (35, "floway:keep_alive"),
        (40, "response.in_progress"),
        (55, "floway:keep_alive"),
        (60, "response.output_item.added"),
        (60, "response.output_item.done"),
        (60, "response.output_item.added"),
        (75, "floway:keep_alive"),
        (80, "response.output_item.done"),
        (95, "floway:keep_alive"),
        (100, "response.completed"),
    ];
    assert_eq!(received, expected.map(|(at, kind)| (at, kind.to_owned())));
}

/// Has Tavily search with `key`.
async fn configure_search(server: &Server, key: &str) {
    let none = json!({ "apiKey": "" });
    let config = json!({
        "backend": "tavily",
        "tavily": { "apiKey": key },
        "microsoftWebIq": none,
        "jina": none,
        "passthroughOpenAiSearch": { "enabled": false, "upstreamId": "", "model": "" },
    });
    let saved = floway_gateway_web_search::config::save_web_search_config(&server.repo, &config).await;
    saved.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_turn_searches_as_it_is_configured_by_then() {
    let server = server(None).await;
    let shimmed = server.repo.call(|repo| {
        let sql = r#"UPDATE upstream_models SET model_json = replace(model_json, '"options":{}', '"options":{"openaiResponsesWebSearch":"shim"}')"#;
        Ok(repo.conn.execute(sql, [])?)
    });
    assert_eq!(shimmed.await.unwrap(), 1);
    let call = json!({ "type": "function_call", "id": "fc", "call_id": "call", "name": "web_search", "arguments": r#"{"search_query":[{"q":"news"}]}"#, "status": "completed" });
    let calls = [
        created(),
        json!({ "type": "response.output_item.added", "output_index": 0, "item": call }),
        json!({ "type": "response.output_item.done", "output_index": 0, "item": call }),
        json!({ "type": "response.completed", "response": { "id": "up", "object": "response", "model": "m-up", "status": "completed", "output": [call] } }),
    ];
    let mut socket = connect(&server).await;
    for key in ["one", "two"] {
        configure_search(&server, key).await;
        script(&server, 0, &calls);
        script(&server, 0, &[created(), added(0, "a"), done(0, "a"), completed()]);
        let search = json!({ "type": "response.create", "model": "m", "input": "hi", "store": false, "tools": [{ "type": "web_search" }] });
        send(&mut socket, search).await;
        while next(&mut socket).await["type"] != "response.completed" {}
        let asked = std::mem::take(&mut *server.script.sent_outside.lock().unwrap());
        let keys = asked.iter().flat_map(|sent| &sent.headers);
        let keys: Vec<_> = keys
            .filter(|(name, _)| name == "authorization")
            .map(|(_, value)| value)
            .collect();
        assert_eq!(keys, [&format!("Bearer {key}")]);
    }
}

/// What a response with a finished and an open item comes to when it is
/// interrupted: after how long each event comes, and the events.
async fn interrupted(server: &Server, socket: &mut Connection) -> (Vec<(u64, String)>, Vec<Value>) {
    script(server, 1, &[created(), added(0, "a"), done(0, "a"), added(1, "b")]);
    // The upstream says no more, but does not hang up.
    {
        let mut answers = server.script.answers.lock().unwrap();
        let chunks = answers.back_mut().unwrap().1.chunks.as_mut().unwrap();
        chunks.extend(vec![floway_json::encode_base64(b": quiet\n\n"); 60]);
    }

    create(socket).await;
    let id = next(socket).await["response"]["id"].clone();
    let mut last = Value::Null;
    while last["type"] != "response.output_item.done" || last["item"]["type"] != "message" {
        last = next(socket).await;
    }
    let mut number = next(socket).await["sequence_number"].as_u64().unwrap();
    let started = Instant::now();
    interrupt(socket, &id).await;
    // Once is enough.
    interrupt(socket, &id).await;
    let (mut times, mut events) = (Vec::new(), Vec::new());
    loop {
        let event = next(socket).await;
        let kind = event["type"].as_str().unwrap().to_owned();
        number += 1;
        assert_eq!(event["sequence_number"], number, "{event}");
        times.push((started.elapsed().as_millis() as u64 / 100, kind.clone()));
        events.push(event);
        if kind == "response.incomplete" {
            break;
        }
    }
    assert!(
        events
            .iter()
            .all(|event| event["response_id"] == id || event["response"]["id"] == id)
    );
    // Neither while it ran nor now does a second interrupt say anything.
    interrupt(socket, &id).await;
    assert!(is_silent(socket).await);
    (times, events)
}

fn of(times: &[(u64, &str)]) -> Vec<(u64, String)> {
    times.iter().map(|(at, kind)| (*at, (*kind).to_owned())).collect()
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_response_keeps_what_was_finished() {
    let server = server(None).await;
    let mut socket = connect(&server).await;
    let (times, events) = interrupted(&server, &mut socket).await;
    let expected = [
        (0, "response.interrupt.accepted"),
        (0, "response.output_item.interrupted"),
        (0, "response.incomplete"),
    ];
    assert_eq!(times, of(&expected));
    assert_eq!(events[0]["event_id"], "i");
    assert_eq!(
        (&events[1]["output_index"], &events[1]["event_id"]),
        (&json!(2), &json!("e"))
    );
    let response = &events[2]["response"];
    assert_eq!(response["incomplete_details"], json!({ "reason": "interrupted" }));
    assert_eq!(
        (&response["status"], &response["store"]),
        (&json!("incomplete"), &json!(true))
    );
    let kept = messages(&response["output"]);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0]["content"][0]["text"], "kept");

    // The conversation goes on from there.
    script(&server, 0, &[created(), begun("response.in_progress"), completed()]);
    let more = json!({ "type": "response.create", "model": "m", "input": "more", "store": false, "previous_response_id": response["id"] });
    send(&mut socket, more).await;
    while next(&mut socket).await["type"] != "response.completed" {}
    let sent = server.script.sent.lock().unwrap().pop().unwrap();
    let sent: Value = serde_json::from_str(&sent.body).unwrap();
    let input = messages(&sent["input"]);
    assert_eq!(input.len(), 3, "{input:?}");
    assert_eq!(input[1]["content"][0]["text"], "kept");

    drop(socket);
    assert_eq!(logs(&server).await, json!([["ok", 200, null], ["ok", 200, null]]));
}

#[tokio::test(start_paused = true)]
async fn an_upstream_may_end_an_interrupted_response_itself() {
    let hard = [
        "response.interrupt.accepted",
        "response.output_item.interrupted",
        "response.incomplete",
    ];
    let cases: [(&str, Vec<(u64, &str)>); 4] = [
        ("accepted", vec![(0, hard[0]), (20, hard[2])]),
        ("rejected", hard.map(|kind| (0, kind)).to_vec()),
        ("silent", hard.map(|kind| (15, kind)).to_vec()),
        (
            "accepted and forgotten",
            vec![(0, hard[0]), (50, hard[1]), (50, hard[2])],
        ),
    ];
    for (answer, expected) in cases {
        let server = server(Some(answer)).await;
        let mut socket = connect(&server).await;
        let (times, _) = interrupted(&server, &mut socket).await;
        assert_eq!(times, of(&expected), "{answer}");
    }
}

#[tokio::test(start_paused = true)]
async fn only_a_response_that_the_client_knows_is_interrupted() {
    let server = server(None).await;
    script(&server, 10, &[created(), completed()]);
    let mut socket = connect(&server).await;
    create(&mut socket).await;
    interrupt(&mut socket, &json!("resp_other")).await;
    // Interrupts do not wait for the response.
    let started = Instant::now();
    let refusal = next(&mut socket).await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!((&refusal["status"], &refusal["event_id"]), (&json!(400), &json!("i")));
    assert_eq!(refusal["error"]["code"], "response_not_found");
    let id = next(&mut socket).await["response"]["id"].clone();
    while next(&mut socket).await["type"] != "response.completed" {}
    // It ended before.
    interrupt(&mut socket, &id).await;
    assert!(is_silent(&mut socket).await);
}

#[tokio::test(start_paused = true)]
async fn a_client_that_leaves_ends_its_response() {
    let server = server(None).await;
    script(&server, 10, &[created(), added(0, "a"), completed()]);
    let mut socket = connect(&server).await;
    create(&mut socket).await;
    next(&mut socket).await;
    let started = Instant::now();
    socket.close(None).await.unwrap();
    // The server says goodbye too.
    assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
    drop(socket);
    let failure = CLIENT_LEFT_WEB_SOCKET;
    let logs = logs(&server).await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(logs, json!([["failed", 500, failure]]));
}
