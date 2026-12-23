//! Claude Code OAuth, setup-token, refresh, and quota probe control-plane
//! actions. Port of `upstreams/claude-code/control-plane/src/routes.ts`.

use std::sync::Arc;

use floway_json::date::iso_string;
use floway_schema::{object, string};
use floway_upstream_claude_code::auth::import::{
    import_from_callback, import_from_credentials_json, import_from_setup_token_callback,
};
use floway_upstream_claude_code::auth::oauth::{ClaudeCodeOAuthFlowKind, SessionTerminatedError, authorize_url};
use floway_upstream_claude_code::{
    AccountHealth, ClaudeCodeUpstream, Holder, KIND, TokenKind, fetch_usage_probe, merge_usage_probe,
    persist_usage_probe, read_claude_code_upstream_state,
};
use floway_upstream_control_plane::actions::{Action, ActionContext, ActionResult, Draft, DraftBody, refused};
use floway_upstream_control_plane::schemas::{oauth_authorize_url_body, record_only_body, upstream_record_envelope};
use floway_upstream_runtime::oauth::find_error;
use floway_upstream_shared::record::UpstreamRecord;
use serde::Deserialize;
use serde_json::json;

const WRONG_KIND: &str = "Upstream is not a Claude Code upstream";

pub fn actions(upstream: &Arc<ClaudeCodeUpstream>) -> Vec<Action> {
    let text = || string().min_length(1);
    let callback = || object(vec![("code", text()), ("verifier", text()), ("state", text())]);
    let oauth_exchange_body = object(vec![
        ("record", upstream_record_envelope()),
        ("credentials_json", text().optional()),
        ("callback", callback().optional()),
    ])
    .refine(
        |body| body.get("credentials_json").is_some() != body.get("callback").is_some(),
        "Provide exactly one of credentials_json or callback",
    );
    let setup_token_exchange_body = object(vec![("record", upstream_record_envelope()), ("callback", callback())]);

    let refreshing = upstream.clone();
    let probing = upstream.clone();

    vec![
        Action::new("/oauth/authorize-url", oauth_authorize_url_body(), |ctx, body| {
            authorize(ctx, body, ClaudeCodeOAuthFlowKind::OAuth)
        }),
        Action::new("/oauth/exchange", oauth_exchange_body, oauth_exchange),
        Action::new("/oauth/refresh", record_only_body(), move |ctx, body| {
            oauth_refresh(refreshing.clone(), ctx, body)
        }),
        Action::new("/setup-token/authorize-url", oauth_authorize_url_body(), |ctx, body| {
            authorize(ctx, body, ClaudeCodeOAuthFlowKind::SetupToken)
        }),
        Action::new("/setup-token/exchange", setup_token_exchange_body, setup_token_exchange),
        Action::new("/probe", record_only_body(), move |ctx, body| {
            probe(probing.clone(), ctx, body)
        }),
    ]
}

#[derive(Deserialize)]
struct AuthorizeBody {
    record: Draft,
    challenge: String,
    state: String,
}

async fn authorize(context: ActionContext, body: AuthorizeBody, kind: ClaudeCodeOAuthFlowKind) -> ActionResult {
    context.host.check_full_access(&body.record.id).await?;
    Ok(json!({ "authorize_url": authorize_url(&body.state, &body.challenge, kind) }))
}

#[derive(Deserialize)]
struct CallbackInput {
    code: String,
    verifier: String,
    state: String,
}

#[derive(Deserialize)]
struct OAuthExchangeBody {
    record: Draft,
    credentials_json: Option<String>,
    callback: Option<CallbackInput>,
}

async fn oauth_exchange(context: ActionContext, body: OAuthExchangeBody) -> ActionResult {
    let record = body.record;
    context.host.check_full_access(&record.id).await?;
    if record.kind != KIND {
        return Err(refused(400, WRONG_KIND));
    }
    let fetcher = context
        .fetcher(record.proxy_fallback_list.as_deref(), Some(&record.id))
        .await
        .map_err(|err| refused(400, err))?;

    let now = || context.now_ms();
    let ingestion = if let Some(credentials_json) = body.credentials_json {
        import_from_credentials_json(&credentials_json, &*fetcher, now).await
    } else if let Some(cb) = body.callback {
        import_from_callback(&cb.code, &cb.verifier, &cb.state, &*fetcher, now).await
    } else {
        return Err(refused(400, "Provide exactly one of credentials_json or callback"));
    }
    .map_err(|err| refused(400, err))?;

    if record.is_saved() {
        let stored = context
            .stored(&record.id)
            .await?
            .ok_or_else(|| refused(404, "Upstream not found"))?;
        if stored.kind != KIND {
            return Err(refused(400, WRONG_KIND));
        }
        let next = UpstreamRecord {
            config: ingestion.config.clone(),
            state: ingestion.state.clone(),
            updated_at: iso_string(context.now_ms()),
            ..stored.record.clone()
        };
        context.host.save_upstream(stored, next).await?;
    }
    Ok(json!({ "patch": { "config": ingestion.config, "state": ingestion.state } }))
}

#[derive(Deserialize)]
struct SetupTokenExchangeBody {
    record: Draft,
    callback: CallbackInput,
}

async fn setup_token_exchange(context: ActionContext, body: SetupTokenExchangeBody) -> ActionResult {
    let record = body.record;
    context.host.check_full_access(&record.id).await?;
    if record.kind != KIND {
        return Err(refused(400, WRONG_KIND));
    }
    let fetcher = context
        .fetcher(record.proxy_fallback_list.as_deref(), Some(&record.id))
        .await
        .map_err(|err| refused(400, err))?;

    let now = || context.now_ms();
    let ingestion = import_from_setup_token_callback(
        &body.callback.code,
        &body.callback.verifier,
        &body.callback.state,
        &*fetcher,
        now,
    )
    .await
    .map_err(|err| refused(400, err))?;

    if record.is_saved() {
        let stored = context
            .stored(&record.id)
            .await?
            .ok_or_else(|| refused(404, "Upstream not found"))?;
        if stored.kind != KIND {
            return Err(refused(400, WRONG_KIND));
        }
        let next = UpstreamRecord {
            config: ingestion.config.clone(),
            state: ingestion.state.clone(),
            updated_at: iso_string(context.now_ms()),
            ..stored.record.clone()
        };
        context.host.save_upstream(stored, next).await?;
    }
    Ok(json!({ "patch": { "config": ingestion.config, "state": ingestion.state } }))
}

async fn oauth_refresh(
    upstream: Arc<ClaudeCodeUpstream>,
    context: ActionContext,
    DraftBody { record }: DraftBody,
) -> ActionResult {
    context.host.check_full_access(&record.id).await?;
    if record.kind != KIND {
        return Err(refused(400, WRONG_KIND));
    }
    if !record.is_saved() {
        return Err(refused(400, "refresh requires a persisted upstream"));
    }

    let parsed_state = read_claude_code_upstream_state(&record.state)?;
    let account = parsed_state.sole();
    if account.state != AccountHealth::Active {
        return Err(refused(
            400,
            format!(
                "Claude Code upstream is {}; re-run OAuth exchange to recover",
                account.state.as_str()
            ),
        ));
    }
    if account.token_kind == TokenKind::SetupToken {
        return Err(refused(
            400,
            "Setup-token credentials cannot be refreshed; re-run setup-token exchange to rotate",
        ));
    }

    let fetcher = context
        .fetcher(record.proxy_fallback_list.as_deref(), Some(&record.id))
        .await
        .map_err(|err| refused(400, err))?;

    let holder = Holder {
        upstream_id: record.id.clone(),
        repo: context.repo.clone(),
        fetcher,
    };
    if let Err(err) = upstream.tokens().acquire(holder, true, None).await {
        if let Some(ended) = find_error::<SessionTerminatedError>(&err) {
            return Err(refused(
                400,
                format!(
                    "Claude Code refresh failed: {}. Re-run OAuth exchange to recover.",
                    ended.upstream_message
                ),
            ));
        }
        return Err(refused(502, err));
    }

    let updated = context
        .stored(&record.id)
        .await?
        .ok_or_else(|| refused(404, "Upstream not found"))?;
    Ok(json!({ "patch": { "state": updated.state } }))
}

async fn probe(
    upstream: Arc<ClaudeCodeUpstream>,
    context: ActionContext,
    DraftBody { record }: DraftBody,
) -> ActionResult {
    context.host.check_full_access(&record.id).await?;
    if record.kind != KIND {
        return Err(refused(400, "Quota probe is only supported for claude-code upstreams"));
    }

    let fetcher = context
        .fetcher(record.proxy_fallback_list.as_deref(), Some(&record.id))
        .await
        .map_err(|err| refused(400, err))?;

    let access_token = if record.is_saved() {
        let holder = Holder {
            upstream_id: record.id.clone(),
            repo: context.repo.clone(),
            fetcher: fetcher.clone(),
        };
        match upstream.tokens().acquire(holder, false, None).await {
            Ok(lease) => lease.entry.token,
            Err(err) => {
                tracing::info!(
                    upstream_id = %record.id,
                    action = "quota_probe",
                    outcome = "error",
                    error = %err,
                    "claude_code_admin_action"
                );
                if let Some(ended) = find_error::<SessionTerminatedError>(&err) {
                    return Err(refused(
                        503,
                        format!("Claude Code refresh failed: {}", ended.upstream_message),
                    ));
                }
                return Err(refused(502, err));
            }
        }
    } else {
        let parsed_state = read_claude_code_upstream_state(&record.state)?;
        match &parsed_state.sole().access_token {
            Some(token) if !token.token.is_empty() => token.token.clone(),
            _ => {
                return Err(refused(
                    400,
                    "Draft account has no fresh access token; run OAuth refresh first",
                ));
            }
        }
    };

    let probe = match fetch_usage_probe(&access_token, &*fetcher, context.now_ms()).await {
        Ok(probe) => probe,
        Err(err) => {
            tracing::info!(
                upstream_id = %record.id,
                action = "quota_probe",
                outcome = "error",
                error = %err,
                "claude_code_admin_action"
            );
            return Err(refused(502, err));
        }
    };

    let merged = merge_usage_probe(read_claude_code_upstream_state(&record.state)?, &probe);
    if record.is_saved() {
        persist_usage_probe(&record.id, &probe, &*context.repo).await?;
    }

    tracing::info!(
        upstream_id = %record.id,
        action = "quota_probe",
        outcome = "ok",
        "claude_code_admin_action"
    );
    Ok(json!({
        "fetched_at": probe.fetched_at,
        "body": probe.body,
        "patch": { "state": merged.to_value() },
    }))
}
