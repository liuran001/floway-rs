//! Asks Anthropic for the usage of an account, as Claude Code does. Port of
//! `upstreams/claude-code/runtime/src/usage-probe.ts`.
//!
//! What comes is kept as it is: fields are added without notice.
//! <https://github.com/Wei-Shaw/sub2api/blob/main/backend/internal/repository/claude_usage_service.go>

use anyhow::{Context as _, Result, anyhow, bail};
use floway_http::{FetchRequest, Fetcher, HttpHeaders};
use floway_json::parse_as_js;
use floway_upstream_runtime::services::{UpstreamRuntimeRepo, record_upstream_metrics};
use serde_json::{Map, Value, json};

use crate::auth::oauth::snippet;
use crate::pipelines::{ANTHROPIC_VERSION, OAUTH_BETA};
use crate::quota::usage_metrics;
use crate::state::Account;

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

/// `ClaudeCodeUsageProbeResult`.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageProbe {
    pub fetched_at: i64,
    pub body: Map<String, Value>,
}

/// `fetchClaudeCodeUsageProbe`.
pub async fn fetch_usage(access_token: &str, fetcher: &dyn Fetcher, now: impl Fn() -> i64) -> Result<UsageProbe> {
    let mut headers = HttpHeaders::new();
    headers.set_secret("authorization", format!("Bearer {access_token}"));
    headers.set("accept", "application/json");
    headers.set("anthropic-beta", OAUTH_BETA);
    headers.set("anthropic-version", ANTHROPIC_VERSION);
    let response = fetcher
        .fetch(FetchRequest {
            url: USAGE_URL.to_owned(),
            method: "GET".to_owned(),
            headers: headers.to_request(),
            body: None,
        })
        .await?;
    let status = response.status;
    let body = response.body.text().await?;
    if !(200..300).contains(&status) {
        bail!("Claude Code /api/oauth/usage returned {status}: {}", snippet(&body));
    }
    let parsed = match body.as_str() {
        "" => Value::Null,
        body => parse_as_js(body).map_err(|error| {
            anyhow!(error).context(format!(
                "Claude Code /api/oauth/usage returned non-JSON body ({status})"
            ))
        })?,
    };
    let body = parsed.as_object().cloned();
    let body = body.with_context(|| format!("Claude Code /api/oauth/usage returned a non-object body ({status})"))?;
    Ok(UsageProbe {
        fetched_at: now(),
        body,
    })
}

/// `mergeClaudeCodeUsageProbe`: `state` with `probe`, unless it knows of a
/// newer one.
pub fn merge_usage(state: Value, probe: &UsageProbe) -> Result<Value> {
    let mut account = Account::read(&state)?;
    if account
        .usage_observed_at()
        .is_some_and(|at| at > probe.fetched_at as f64)
    {
        return Ok(state);
    }
    account.set(
        "usageProbeSnapshot",
        json!({ "fetchedAt": probe.fetched_at, "data": probe.body }),
    );
    Ok(account.into_state())
}

/// `persistClaudeCodeUsageProbe`.
pub async fn persist_usage(upstream_id: &str, probe: UsageProbe, repo: &dyn UpstreamRuntimeRepo) -> Result<()> {
    let own = probe.clone();
    repo.save_state(upstream_id, Box::new(move |current, _| merge_usage(current, &own)))
        .await?;
    record_upstream_metrics(repo, upstream_id, &usage_metrics(&probe.body), probe.fetched_at).await
}
