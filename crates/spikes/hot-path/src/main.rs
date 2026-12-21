//! Performance spike, not product code: the OpenAI Chat Completions hot path
//! of the Floway Node target, reimplemented with the same per-request work so
//! the two can be load-tested side by side (`bench/run.mjs`).
//!
//! Per request, like the Node target:
//! - authenticate the API key against `api_keys`/`users` in SQLite;
//! - resolve the model to its upstream from the catalog loaded at startup;
//! - parse the client JSON, force `stream: true` and
//!   `stream_options.include_usage`, forward it;
//! - parse every upstream SSE event as JSON, rewrite its id, and re-emit it
//!   (streaming clients) or fold it into one `chat.completion` (others);
//! - seal a `reasoning_opaque` blob (HKDF-SHA256 subkey + AES-256-GCM);
//! - record `request_logs`, `usage`, `usage_requests`, `performance_summary`,
//!   `performance_buckets` and `api_keys.last_used_at` in one transaction on
//!   the single SQLite connection.
//!
//! Environment: FLOWAY_DB_PATH, HOST, PORT (same defaults as the gateway).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::Context as _;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures_util::StreamExt as _;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::sync::{mpsc, oneshot};

#[derive(Clone)]
struct Route {
    upstream_id: String,
    url: String,
    authorization: HeaderValue,
}

struct Caller {
    key_id: String,
    user_id: i64,
    server_secret: String,
}

struct LogRecord {
    id: String,
    started_ms: u64,
    key_id: String,
    user_id: i64,
    upstream_id: String,
    model: String,
    stream: bool,
    status: u16,
    duration_ms: u64,
    ttft_ms: Option<u64>,
    tpot_us: Option<u64>,
    input_tokens: u64,
    output_tokens: u64,
    request_bytes: usize,
    response_bytes: usize,
}

enum DbCommand {
    Auth(String, oneshot::Sender<anyhow::Result<Option<Caller>>>),
    Log(Box<LogRecord>),
}

struct App {
    db: mpsc::UnboundedSender<DbCommand>,
    routes: HashMap<String, Route>,
    client: reqwest::Client,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    rand::fill(&mut buf[..]);
    hex(&buf)
}

fn hour_bucket(ms: u64) -> String {
    let secs = ms / 1000;
    let days = (secs / 86_400) as i64;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}", secs % 86_400 / 3600)
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 }, m, d)
}

fn iso_now() -> String {
    let ms = now_ms();
    let (y, m, d) = civil_from_days((ms / 1000 / 86_400) as i64);
    let s = ms / 1000 % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        s / 3600,
        s % 3600 / 60,
        s % 60,
        ms % 1000
    )
}

/// The single SQLite connection, owned by one thread like the Node target's.
fn db_thread(path: String, mut rx: mpsc::UnboundedReceiver<DbCommand>) -> anyhow::Result<()> {
    let mut conn = Connection::open(&path)?;
    conn.execute_batch("PRAGMA foreign_keys = ON")?;
    // Bench-only knob, applied to the Node target the same way.
    if let Ok(pragmas) = std::env::var("BENCH_SQLITE_PRAGMAS") {
        conn.execute_batch(&pragmas)?;
    }
    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            DbCommand::Auth(key, reply) => {
                let result = conn
                    .prepare_cached(
                        "SELECT k.id, k.user_id, k.server_secret FROM api_keys k JOIN users u ON u.id = k.user_id \
                         WHERE k.key = ?1 AND k.enabled = 1 AND k.deleted_at IS NULL AND u.deleted_at IS NULL AND u.enabled = 1",
                    )
                    .and_then(|mut stmt| {
                        stmt.query_row([key], |r| {
                            Ok(Caller { key_id: r.get(0)?, user_id: r.get(1)?, server_secret: r.get(2)? })
                        })
                        .optional()
                    })
                    .map_err(anyhow::Error::from);
                let _ = reply.send(result);
            }
            DbCommand::Log(record) => {
                if let Err(err) = write_log(&mut conn, &record) {
                    eprintln!("[log] {err:#}");
                }
            }
        }
    }
    Ok(())
}

fn write_log(conn: &mut Connection, r: &LogRecord) -> anyhow::Result<()> {
    // Same commit layout as the Node target: the request log, the usage group,
    // the performance group and `last_used_at` each commit on their own.
    let hour = hour_bucket(r.started_ms);
    let usage_detail = json!({"metrics": [
        {"metric": "input_tokens", "quantity": r.input_tokens.to_string(), "unitPrice": null, "cost": null},
        {"metric": "output_tokens", "quantity": r.output_tokens.to_string(), "unitPrice": null, "cost": null},
    ]})
    .to_string();
    let admin_meta = json!({"clientIp": "127.0.0.1", "runtimeLocation": "LOCAL", "requestBytes": r.request_bytes, "responseBytes": r.response_bytes}).to_string();
    conn.prepare_cached(
        "INSERT INTO request_logs (id, started_at, created_at, user_id, key_id, upstream_id, method, path, operation, requested_model, model, \
         is_stream, status, outcome, duration_ms, ttft_ms, tpot_us, input_tokens, output_tokens, usage_detail_json, admin_meta_json) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'POST', '/v1/chat/completions', 'chat', ?7, ?7, ?8, ?9, 'ok', ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
    )?
    .execute(params![
        r.id, r.started_ms as i64, now_ms() as i64, r.user_id, r.key_id, r.upstream_id, r.model, r.stream as i64, r.status,
        r.duration_ms as i64, r.ttft_ms.map(|v| v as i64), r.tpot_us.map(|v| v as i64), r.input_tokens as i64,
        r.output_tokens as i64, usage_detail, admin_meta
    ])?;
    let tx = conn.transaction()?;
    for (metric, quantity) in [("input_tokens", r.input_tokens), ("output_tokens", r.output_tokens)] {
        let updated = tx
            .prepare_cached(
                "UPDATE usage SET quantity = CAST(CAST(quantity AS INTEGER) + ?1 AS TEXT) \
                 WHERE key_id = ?2 AND model = ?3 AND COALESCE(upstream, '') = ?4 AND hour = ?5 AND pricing_selector = '{}' AND metric = ?6",
            )?
            .execute(params![quantity as i64, r.key_id, r.model, r.upstream_id, hour, metric])?;
        if updated == 0 {
            tx.prepare_cached("INSERT INTO usage (key_id, model, upstream, hour, pricing_selector, metric, quantity) VALUES (?1, ?2, ?3, ?4, '{}', ?5, ?6)")?
                .execute(params![r.key_id, r.model, r.upstream_id, hour, metric, quantity.to_string()])?;
        }
    }
    let updated = tx
        .prepare_cached("UPDATE usage_requests SET requests = requests + 1 WHERE key_id = ?1 AND model = ?2 AND COALESCE(upstream, '') = ?3 AND hour = ?4 AND pricing_selector = '{}'")?
        .execute(params![r.key_id, r.model, r.upstream_id, hour])?;
    if updated == 0 {
        tx.prepare_cached("INSERT INTO usage_requests (key_id, model, upstream, hour, pricing_selector, requests) VALUES (?1, ?2, ?3, ?4, '{}', 1)")?
            .execute(params![r.key_id, r.model, r.upstream_id, hour])?;
    }
    tx.commit()?;
    let tx = conn.transaction()?;
    tx.prepare_cached(
        "INSERT INTO performance_summary (hour, key_id, model, upstream, operation, runtime_location, requests, ttft_samples_ok, tpot_samples, ttft_ms_sum, tpot_us_sum) \
         VALUES (?1, ?2, ?3, ?4, 'chat', 'LOCAL', 1, ?5, ?6, ?7, ?8) \
         ON CONFLICT (hour, key_id, model, upstream, operation, runtime_location) DO UPDATE SET \
         requests = requests + 1, ttft_samples_ok = ttft_samples_ok + excluded.ttft_samples_ok, tpot_samples = tpot_samples + excluded.tpot_samples, \
         ttft_ms_sum = ttft_ms_sum + excluded.ttft_ms_sum, tpot_us_sum = tpot_us_sum + excluded.tpot_us_sum",
    )?
    .execute(params![
        hour, r.key_id, r.model, r.upstream_id, r.ttft_ms.is_some() as i64, r.tpot_us.is_some() as i64,
        r.ttft_ms.unwrap_or(0) as i64, r.tpot_us.unwrap_or(0) as i64
    ])?;
    for (metric, value) in [("ttft_ms", r.ttft_ms), ("tpot_us", r.tpot_us)] {
        let Some(value) = value else { continue };
        let lower = if value == 0 {
            0
        } else {
            1u64 << (63 - value.leading_zeros())
        };
        tx.prepare_cached(
            "INSERT INTO performance_buckets (hour, key_id, model, upstream, operation, runtime_location, metric, lower, upper, count) \
             VALUES (?1, ?2, ?3, ?4, 'chat', 'LOCAL', ?5, ?6, ?7, 1) \
             ON CONFLICT (hour, key_id, model, upstream, operation, runtime_location, metric, lower) DO UPDATE SET count = count + 1",
        )?
        .execute(params![hour, r.key_id, r.model, r.upstream_id, metric, lower as i64, (lower * 2) as i64])?;
    }
    tx.commit()?;
    conn.prepare_cached("UPDATE api_keys SET last_used_at = ?1 WHERE id = ?2")?
        .execute(params![iso_now(), r.key_id])?;
    Ok(())
}

fn load_routes(path: &str) -> anyhow::Result<HashMap<String, Route>> {
    let conn = Connection::open(path)?;
    let mut stmt = conn.prepare(
        "SELECT m.model_id, u.id, u.config_json FROM upstream_models m JOIN upstreams u ON u.id = m.upstream_id \
         WHERE u.enabled = 1 AND m.disabled = 0 ORDER BY u.sort_order",
    )?;
    let mut routes = HashMap::new();
    for row in stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    })? {
        let (model, upstream_id, config) = row?;
        let config: Value = serde_json::from_str(&config)?;
        let base = config["baseUrl"].as_str().context("baseUrl")?.trim_end_matches('/');
        let key = config["apiKey"].as_str().unwrap_or("");
        routes.entry(model).or_insert(Route {
            upstream_id,
            url: format!("{base}/v1/chat/completions"),
            authorization: HeaderValue::from_str(&format!("Bearer {key}"))?,
        });
    }
    Ok(routes)
}

fn error(status: StatusCode, message: &str) -> Response {
    let mut res = (
        status,
        axum::Json(json!({"error": {"message": message, "type": "invalid_request_error"}})),
    )
        .into_response();
    res.headers_mut()
        .insert("access-control-allow-origin", HeaderValue::from_static("*"));
    res
}

/// HKDF-SHA256 subkey of the API key's server secret, then AES-256-GCM over a
/// small state document, as the Node target seals `reasoning_opaque`.
fn seal_opaque(server_secret: &str, payload: &Value) -> String {
    let ikm = server_secret.as_bytes();
    let hk = hkdf::Hkdf::<Sha256>::new(Some(b"floway:server-secret:v1"), ikm);
    let mut key = [0u8; 32];
    hk.expand(b"floway:server-secret:subkey:v1:responses-content", &mut key)
        .expect("32-byte okm");
    let cipher = Aes256Gcm::new(&key.into());
    let mut nonce = [0u8; 12];
    rand::fill(&mut nonce);
    let sealed = cipher
        .encrypt(&Nonce::from(nonce), payload.to_string().as_bytes())
        .expect("aes-gcm");
    let mut out = nonce.to_vec();
    out.extend_from_slice(&sealed);
    base64(&out)
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        s.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    s
}

async fn chat(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    let started = Instant::now();
    let started_ms = now_ms();
    let Some(key) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return error(StatusCode::UNAUTHORIZED, "Missing API key.");
    };
    let (tx, rx) = oneshot::channel();
    if app.db.send(DbCommand::Auth(key.to_owned(), tx)).is_err() {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "database unavailable");
    }
    let caller = match rx.await {
        Ok(Ok(Some(caller))) => caller,
        Ok(Ok(None)) => return error(StatusCode::UNAUTHORIZED, "Invalid API key."),
        _ => return error(StatusCode::INTERNAL_SERVER_ERROR, "auth failed"),
    };

    let request_bytes = body.len();
    let mut payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return error(StatusCode::BAD_REQUEST, "Invalid JSON body."),
    };
    let model = payload["model"].as_str().unwrap_or("").to_owned();
    let Some(route) = app.routes.get(&model).cloned() else {
        return error(StatusCode::NOT_FOUND, "Model not found.");
    };
    let client_stream = payload["stream"].as_bool().unwrap_or(false);
    payload["stream"] = Value::Bool(true);
    payload["stream_options"] = json!({"include_usage": true});

    let upstream = match app
        .client
        .post(&route.url)
        .header(header::AUTHORIZATION, route.authorization.clone())
        .header(header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&payload).expect("serialize"))
        .send()
        .await
    {
        Ok(res) => res,
        Err(err) => return error(StatusCode::BAD_GATEWAY, &err.to_string()),
    };
    let status = upstream.status().as_u16();
    let response_id = format!("chatcmpl-{}", random_hex(16));
    let (out_tx, out_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    let db = app.db.clone();
    let opaque_secret = caller.server_secret.clone();

    let pump = async move {
        let mut events = upstream.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let mut ttft: Option<u64> = None;
        let mut first_token_at: Option<Instant> = None;
        let mut usage = (0u64, 0u64);
        let mut content = String::new();
        let mut finish: Value = Value::Null;
        let mut response_bytes = 0usize;
        let mut created = Value::Null;
        'read: while let Some(chunk) = events.next().await {
            let Ok(chunk) = chunk else { break };
            buf.extend_from_slice(&chunk);
            while let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
                let frame: Vec<u8> = buf.drain(..pos + 2).collect();
                let Some(data) = frame.strip_prefix(b"data: ") else {
                    continue;
                };
                let data = &data[..data.len() - 2];
                if data == b"[DONE]" {
                    if client_stream {
                        let bytes = Bytes::from_static(b"data: [DONE]\n\n");
                        response_bytes += bytes.len();
                        let _ = out_tx.send(Ok(bytes)).await;
                    }
                    break 'read;
                }
                let Ok(mut event) = serde_json::from_slice::<Value>(data) else {
                    continue;
                };
                event["id"] = Value::String(response_id.clone());
                if created.is_null() {
                    created = event["created"].clone();
                }
                if let Some(u) = event.get("usage").filter(|u| !u.is_null()) {
                    usage = (
                        u["prompt_tokens"].as_u64().unwrap_or(0),
                        u["completion_tokens"].as_u64().unwrap_or(0),
                    );
                }
                if let Some(choice) = event["choices"].get(0) {
                    if let Some(text) = choice["delta"]["content"].as_str() {
                        if !text.is_empty() && ttft.is_none() {
                            ttft = Some(started.elapsed().as_millis() as u64);
                            first_token_at = Some(Instant::now());
                        }
                        if !client_stream {
                            content.push_str(text);
                        }
                    }
                    if !choice["finish_reason"].is_null() {
                        finish = choice["finish_reason"].clone();
                    }
                }
                if client_stream {
                    let mut line = Vec::with_capacity(data.len() + 8);
                    line.extend_from_slice(b"data: ");
                    serde_json::to_writer(&mut line, &event).expect("serialize event");
                    line.extend_from_slice(b"\n\n");
                    response_bytes += line.len();
                    if out_tx.send(Ok(Bytes::from(line))).await.is_err() {
                        break 'read;
                    }
                }
            }
        }
        if !client_stream {
            let opaque = seal_opaque(&opaque_secret, &json!({"v": 1, "id": response_id, "model": model}));
            let body = json!({
                "id": response_id, "object": "chat.completion", "created": created, "model": model,
                "choices": [{"index": 0, "logprobs": null, "message": {"role": "assistant", "content": content, "refusal": null, "reasoning_opaque": opaque}, "finish_reason": finish}],
                "usage": {"prompt_tokens": usage.0, "completion_tokens": usage.1, "total_tokens": usage.0 + usage.1},
            });
            let bytes = Bytes::from(serde_json::to_vec(&body).expect("serialize"));
            response_bytes += bytes.len();
            let _ = out_tx.send(Ok(bytes)).await;
        }
        drop(out_tx);
        let tpot_us = match (first_token_at, usage.1) {
            (Some(at), n) if n > 1 => Some(at.elapsed().as_micros() as u64 / (n - 1)),
            _ => None,
        };
        let _ = db.send(DbCommand::Log(Box::new(LogRecord {
            id: random_hex(13).to_uppercase(),
            started_ms,
            key_id: caller.key_id,
            user_id: caller.user_id,
            upstream_id: route.upstream_id,
            model,
            stream: client_stream,
            status,
            duration_ms: started.elapsed().as_millis() as u64,
            ttft_ms: ttft,
            tpot_us,
            input_tokens: usage.0,
            output_tokens: usage.1,
            request_bytes,
            response_bytes,
        })));
    };
    tokio::spawn(pump);

    let stream = tokio_stream_from(out_rx);
    let mut res = Response::new(Body::from_stream(stream));
    let h = res.headers_mut();
    h.insert("access-control-allow-origin", HeaderValue::from_static("*"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(if client_stream {
            "text/event-stream; charset=utf-8"
        } else {
            "application/json"
        }),
    );
    res
}

fn tokio_stream_from(
    mut rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let db_path = std::env::var("FLOWAY_DB_PATH").unwrap_or_else(|_| "./data/floway.db".into());
    let host = std::env::var("HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8788);

    let routes = load_routes(&db_path)?;
    let (db_tx, db_rx) = mpsc::unbounded_channel();
    let path = db_path.clone();
    std::thread::spawn(move || {
        if let Err(err) = db_thread(path, db_rx) {
            eprintln!("[db] {err:#}");
        }
    });
    let app = Arc::new(App {
        db: db_tx,
        routes,
        client: reqwest::Client::builder().pool_max_idle_per_host(1024).build()?,
    });
    let router = Router::new().route("/v1/chat/completions", post(chat)).with_state(app);
    let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
    println!("Floway listening on http://localhost:{}", listener.local_addr()?.port());
    axum::serve(listener, router).await?;
    Ok(())
}
