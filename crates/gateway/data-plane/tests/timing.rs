//! What clients get of slow upstreams, and what is written down of clients
//! that leave, after `early-stream_test.ts`, `sse-stream_test.ts` and
//! `hosts/http_test.ts` of `gateway/data-plane`.

mod support;

use std::time::Duration;

use axum::body::{Body, BodyDataStream};
use floway_gateway_repo::request_logs::RequestLogFilter;
use futures_util::StreamExt;
use serde_json::{Value, json};
use support::{Answer, Sent, Server};
use tokio::time::Instant;

const SETUP: &str = r#"
    INSERT INTO api_keys (id, user_id, name, key, created_at, server_secret)
    VALUES ('k', 1, 'k', 'sk', '2026', '0101010101010101010101010101010101010101010101010101010101010101');
    INSERT INTO upstreams (id, kind, name, created_at, updated_at, config_json, proxy_fallback_list_json, hue)
    VALUES ('u', 'custom', 'U', 'x', 'x', '{"baseUrl":"https://u.example"}', '[{"id":"direct_fetch"}]', 0);
    INSERT INTO upstream_models (upstream_id, model_id, upstream_model_id, kind, source, model_json)
    VALUES ('u', 'm', 'm', 'generation', 'auto',
        '{"id":"m","upstreamModelId":"m","kind":"generation","limits":{},"endpoints":{"openaiCompletions":{}},"opaqueBlobCompatibilityScope":{"bindToUpstream":true},"options":{}}');
"#;
const EARLY: &str = r#"
    INSERT INTO client_settings (scope, scope_id, settings_json, updated_at)
    VALUES ('key', 'k', '{"earlyStreamResponse":{"mode":"per-protocol","protocols":{"openaiCompletions":true}}}', 'x');
"#;

fn events(waits: (u64, u64), events: &[&str]) -> Answer {
    let chunk = |event: &&str| floway_json::encode_base64(format!("data: {event}\n\n").as_bytes());
    Answer {
        headers: vec![("content-type".into(), "text/event-stream".into())],
        chunks: Some(events.iter().map(chunk).collect()),
        waits,
        ..Answer::default()
    }
}

const TEXT: &str = r#"{"id":"c","choices":[{"text":"a","index":0,"finish_reason":"stop"}]}"#;
const USAGE: &str = r#"{"id":"c","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;

async fn ask(server: &Server, answer: Answer) -> axum::response::Response {
    server
        .script
        .answers
        .lock()
        .unwrap()
        .push_back((Sent::default(), answer));
    let request = http::Request::post("/v1/completions")
        .header("authorization", "Bearer sk")
        .body(Body::from(r#"{"model":"m","prompt":"p","stream":true}"#));
    server.request(request.unwrap()).await
}

async fn next(body: &mut BodyDataStream) -> Option<String> {
    let chunk = body.next().await?.unwrap();
    Some(String::from_utf8(chunk.to_vec()).unwrap())
}

/// What the request log and the usage say of the only request.
async fn record(server: &Server) -> Value {
    server.settle().await;
    let read = server.repo.call(|repo| {
        let log = "SELECT outcome, status, error_summary, input_tokens FROM request_logs";
        let logs = repo.all(log, [], |row| {
            let (outcome, status) = (row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?);
            let (error, input) = (row.get::<_, Option<String>>(2)?, row.get::<_, i64>(3)?);
            Ok(json!([outcome, status, error, input]))
        })?;
        let requests = repo.all("SELECT requests FROM usage_requests", [], |row| row.get::<_, i64>(0))?;
        Ok(json!({ "logs": logs, "requests": requests }))
    });
    read.await.unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_silent_stream_is_kept_alive() {
    let server = Server::new(SETUP.into()).await;
    let response = ask(&server, events((0, 40), &[TEXT, "[DONE]"])).await;
    let (started, mut body) = (Instant::now(), response.into_body().into_data_stream());
    let mut received = Vec::new();
    while let Some(chunk) = next(&mut body).await {
        received.push((started.elapsed().as_secs(), chunk.starts_with("data: ")));
    }
    // Events start the wait anew.
    let comments = [
        (15, false),
        (30, false),
        (40, true),
        (55, false),
        (70, false),
        (80, true),
    ];
    assert_eq!(received, comments);
}

#[tokio::test(start_paused = true)]
async fn a_stream_is_promised_early_if_the_client_asks_for_it() {
    let is_late = |answer: Answer| async move {
        let server = Server::new(format!("{SETUP}{EARLY}")).await;
        let started = Instant::now();
        let response = ask(&server, answer).await;
        let head = (started.elapsed().as_secs(), response.status().as_u16());
        let mut body = response.into_body().into_data_stream();
        let mut received = String::new();
        while let Some(chunk) = next(&mut body).await {
            received.push_str(&chunk);
        }
        (head, received)
    };
    let refusal = |wait| Answer {
        status: Some(429),
        headers: vec![("content-type".into(), "application/json".into())],
        chunks: Some(vec![floway_json::encode_base64(
            br#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#,
        )]),
        waits: (wait, 0),
        ..Answer::default()
    };

    let (head, received) = is_late(events((8, 0), &[TEXT, "[DONE]"])).await;
    assert_eq!(head, (5, 200));
    assert!(received.ends_with("data: [DONE]\n\n"), "{received}");
    let (head, received) = is_late(refusal(8)).await;
    assert_eq!(head, (5, 200));
    assert_eq!(
        received,
        ": keepalive\n\ndata: {\"error\":{\"message\":\"slow down\",\"type\":\"rate_limit_error\"}}\n\n"
    );
    // What fails sooner keeps its status.
    let (head, _) = is_late(refusal(4)).await;
    assert_eq!(head, (4, 429));

    // Nobody asked.
    let server = Server::new(SETUP.into()).await;
    let started = Instant::now();
    let response = ask(&server, refusal(8)).await;
    assert_eq!((started.elapsed().as_secs(), response.status().as_u16()), (8, 429));
}

#[tokio::test(start_paused = true)]
async fn a_client_that_leaves_is_written_down() {
    // Before the upstream answers.
    let server = Server::new(SETUP.into()).await;
    let left = tokio::time::timeout(Duration::from_secs(3), ask(&server, events((10, 0), &[TEXT]))).await;
    assert!(left.is_err());
    let expected = json!({ "logs": [["aborted", 499, "Client disconnected", 0]], "requests": [] });
    assert_eq!(record(&server).await, expected);

    // Within the stream, before and after the usage was reported.
    for (chunks, input, requests) in [(1, 0, vec![]), (3, 3, vec![1])] {
        let server = Server::new(SETUP.into()).await;
        let response = ask(&server, events((0, 1), &[TEXT, TEXT, USAGE, TEXT, "[DONE]"])).await;
        let mut body = response.into_body().into_data_stream();
        for _ in 0..chunks {
            next(&mut body).await.unwrap();
        }
        drop(body);
        let expected =
            json!({ "logs": [["failed", 200, "Client cancelled response stream", input]], "requests": requests });
        assert_eq!(record(&server).await, expected);
    }
}

/// The samples of an upstream's performance, and the failures and those of the
/// client among them that the request log counts.
async fn judged(server: &Server) -> (Vec<(i64, i64)>, i64, i64) {
    server.settle().await;
    let read = server.repo.call(|repo| {
        let samples = "SELECT requests, errors_with_output + errors_no_output FROM performance_summary";
        let samples = repo.all(samples, [], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let stats = repo.request_logs().stats(&RequestLogFilter::default(), None)?;
        Ok((samples, stats.error_requests, stats.client_error_requests))
    });
    read.await.unwrap()
}

#[tokio::test(start_paused = true)]
async fn only_failures_of_the_service_count_against_it() {
    // The client left before the answer, and within it.
    let server = Server::new(SETUP.into()).await;
    let left = tokio::time::timeout(Duration::from_secs(3), ask(&server, events((10, 0), &[TEXT]))).await;
    assert!(left.is_err());
    assert_eq!(judged(&server).await, (vec![], 1, 1));
    let server = Server::new(SETUP.into()).await;
    let response = ask(&server, events((0, 1), &[TEXT, TEXT, USAGE, "[DONE]"])).await;
    let mut body = response.into_body().into_data_stream();
    next(&mut body).await.unwrap();
    drop(body);
    assert_eq!(judged(&server).await, (vec![], 1, 1));

    for (status, expected) in [
        (400, (vec![], 1, 1)),
        (429, (vec![(1, 1)], 1, 0)),
        (500, (vec![(1, 1)], 1, 0)),
    ] {
        let server = Server::new(SETUP.into()).await;
        let refusal = Answer {
            status: Some(status),
            headers: vec![("content-type".into(), "application/json".into())],
            chunks: Some(vec![floway_json::encode_base64(br#"{"error":{"message":"no"}}"#)]),
            ..Answer::default()
        };
        assert_eq!(ask(&server, refusal).await.status().as_u16(), status);
        assert_eq!(judged(&server).await, expected, "{status}");
    }
}
