//! Active quota probe against Anthropic's `GET /api/oauth/usage` endpoint,
//! with single-flight coalescing and short TTL caching (3m success / 1m error,
//! matching sub2api's `AccountUsageService`).
//! Port of `upstreams/claude-code/runtime/src/usage-probe.ts`.
//! <https://github.com/Wei-Shaw/sub2api/blob/main/backend/internal/repository/claude_usage_service.go>

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use floway_http::{FetchRequest, Fetcher};
use floway_json::date::{self, iso_string};
use floway_json::{parse_as_js, string};
use floway_upstream_runtime::oauth::OAuthFlights;
use floway_upstream_runtime::services::{UpstreamRuntimeRepo, record_upstream_metrics};
use parking_lot::Mutex;
use serde_json::{Map, Value};

use crate::constants::{CLAUDE_CODE_OAUTH_USER_AGENT, CLAUDE_CODE_USAGE_PROBE_URL, OAUTH_BETA_TOKEN};
use crate::state::{
    ClaudeCodeUpstreamState, ClaudeCodeUsageProbeSnapshotEntry, claude_code_probe_metrics,
    read_claude_code_upstream_state, replace_sole_account,
};

const PROBE_SUCCESS_TTL_MS: i64 = 3 * 60 * 1000;
const PROBE_ERROR_TTL_MS: i64 = 60 * 1000;

#[derive(Debug, Clone)]
pub struct ClaudeCodeUsageProbeResult {
    pub fetched_at: String,
    pub body: Map<String, Value>,
}

enum CachedProbe {
    Ok {
        expires_at: i64,
        result: ClaudeCodeUsageProbeResult,
    },
    Err {
        expires_at: i64,
        message: String,
    },
}

/// Coalesces concurrent `/api/oauth/usage` requests per upstream and caches
/// recent results (3m on success, 1m on failure).
#[derive(Default)]
pub struct UsageProbeCache {
    entries: Arc<Mutex<HashMap<String, CachedProbe>>>,
    flights: Arc<OAuthFlights<ClaudeCodeUsageProbeResult>>,
}

impl UsageProbeCache {
    /// Fetches usage for `upstream_id`, coalescing concurrent callers and
    /// serving cached entries unless `bypass_cache` is true.
    pub async fn fetch_cached(
        &self,
        upstream_id: &str,
        access_token: String,
        fetcher: Arc<dyn Fetcher>,
        now_ms: i64,
        bypass_cache: bool,
    ) -> Result<ClaudeCodeUsageProbeResult> {
        if !bypass_cache && let Some(entry) = self.entries.lock().get(upstream_id) {
            match entry {
                CachedProbe::Ok { expires_at, result } if *expires_at > now_ms => {
                    return Ok(result.clone());
                }
                CachedProbe::Err { expires_at, message } if *expires_at > now_ms => {
                    return Err(anyhow!("{message}"));
                }
                _ => {}
            }
        }

        let entries = self.entries.clone();
        let key = upstream_id.to_owned();
        self.flights
            .run(key.clone(), async move {
                match fetch_usage_probe(&access_token, &*fetcher, now_ms).await {
                    Ok(result) => {
                        entries.lock().insert(
                            key,
                            CachedProbe::Ok {
                                expires_at: now_ms + PROBE_SUCCESS_TTL_MS,
                                result: result.clone(),
                            },
                        );
                        Ok(result)
                    }
                    Err(err) => {
                        entries.lock().insert(
                            key,
                            CachedProbe::Err {
                                expires_at: now_ms + PROBE_ERROR_TTL_MS,
                                message: err.to_string(),
                            },
                        );
                        Err(err)
                    }
                }
            })
            .await
    }
}

/// `fetchClaudeCodeUsageProbe`.
pub async fn fetch_usage_probe(
    access_token: &str,
    fetcher: &dyn Fetcher,
    now_ms: i64,
) -> Result<ClaudeCodeUsageProbeResult> {
    let response = fetcher
        .fetch(FetchRequest {
            url: CLAUDE_CODE_USAGE_PROBE_URL.to_owned(),
            method: "GET".to_owned(),
            headers: vec![
                ("authorization".to_owned(), format!("Bearer {access_token}")),
                ("accept".to_owned(), "application/json".to_owned()),
                ("user-agent".to_owned(), CLAUDE_CODE_OAUTH_USER_AGENT.to_owned()),
                ("anthropic-beta".to_owned(), OAUTH_BETA_TOKEN.to_owned()),
                ("anthropic-version".to_owned(), "2023-06-01".to_owned()),
            ],
            body: None,
        })
        .await?;

    let status = response.status;
    let bytes = response.body.collect().await?;
    let raw_text = String::from_utf8_lossy(&bytes);

    if !(200..300).contains(&status) {
        let snippet = string::truncated(&raw_text, 256).unwrap_or_else(|| raw_text.into_owned());
        bail!("Claude Code /api/oauth/usage returned {status}: {snippet}");
    }

    let parsed = if raw_text.is_empty() {
        Value::Null
    } else {
        parse_as_js(&raw_text)
            .with_context(|| format!("Claude Code /api/oauth/usage returned non-JSON body ({status})"))?
    };

    let body = parsed
        .as_object()
        .with_context(|| format!("Claude Code /api/oauth/usage returned a non-object body ({status})"))?
        .clone();

    Ok(ClaudeCodeUsageProbeResult {
        fetched_at: iso_string(now_ms),
        body,
    })
}

/// `mergeClaudeCodeUsageProbe`.
pub fn merge_usage_probe(
    state: ClaudeCodeUpstreamState,
    probe: &ClaudeCodeUsageProbeResult,
) -> ClaudeCodeUpstreamState {
    let fetched_at = date::parse(&probe.fetched_at).unwrap_or(0) as f64;
    if let Some(previous) = &state.sole().usage_probe_snapshot
        && previous.fetched_at > fetched_at
    {
        return state;
    }
    replace_sole_account(state, |mut account| {
        account.usage_probe_snapshot = Some(ClaudeCodeUsageProbeSnapshotEntry {
            fetched_at,
            data: probe.body.clone(),
        });
        account
    })
}

/// `persistClaudeCodeUsageProbe`.
pub async fn persist_usage_probe(
    upstream_id: &str,
    probe: &ClaudeCodeUsageProbeResult,
    repo: &dyn UpstreamRuntimeRepo,
) -> Result<()> {
    let probe_clone = probe.clone();
    let write = move |current: Value, _| {
        let state = read_claude_code_upstream_state(&current)?;
        Ok(merge_usage_probe(state, &probe_clone).to_value())
    };
    repo.save_state(upstream_id, Box::new(write)).await?;
    let metrics = claude_code_probe_metrics(&probe.body);
    let ts = date::parse(&probe.fetched_at).unwrap_or_else(|| repo.now_ms());
    record_upstream_metrics(repo, upstream_id, &metrics, ts).await
}
