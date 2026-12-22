//! Port of Floway's `upstreams/copilot/control-plane`. Credentials come from
//! signing in at GitHub, never from the form.

use std::sync::Arc;

use anyhow::{Result, bail};
use floway_http::Fetcher;
use floway_json::date::{self, iso_string};
use floway_json::parse_as_js;
use floway_schema::{Shape, object, string, unknown};
use floway_upstream_control_plane::actions::{
    Action, ActionContext, ActionFault, ActionResult, Draft, DraftBody, refused,
};
use floway_upstream_control_plane::schemas::{record_only_body, upstream_record_envelope};
use floway_upstream_control_plane::{Secrets, Serialized, UpstreamControlPlane, has_secret};
use floway_upstream_copilot::{
    CopilotState, DeviceFlow, KIND, Seat, copilot_config, fetch_usage, fetch_user, normalize_github_host,
    parse_copilot_config, poll_device_flow, put_quota, put_seat, read_seat, read_usage, start_device_flow,
};
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::record::UpstreamRecord;
use serde::Deserialize;
use serde_json::{Map, Value, json};

pub struct CopilotControlPlane;

impl UpstreamControlPlane for CopilotControlPlane {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn create_fields(&self) -> Shape {
        vec![("config", unknown()), ("state", unknown().optional())]
    }

    fn normalize_config(&self, record: &UpstreamRecord) -> Result<Value> {
        let config = parse_copilot_config(&record.config, |field, expected| {
            ValidationError(format!("Malformed copilot upstream config: {field} must be {expected}"))
        })?;
        Ok(config.to_config())
    }

    fn normalize_import_config(&self, record: &UpstreamRecord) -> Result<Value> {
        let config = parse_copilot_config(&record.config, |field, expected| {
            ValidationError(format!("{field} must be {expected}"))
        })?;
        Ok(config.to_config())
    }

    fn merge_config_patch(&self, _: &UpstreamRecord, _: &Map<String, Value>) -> Result<Value> {
        bail!("Use POST /api/upstreams/copilot/oauth/device-login/poll to update copilot credentials")
    }

    fn validate_create_state(&self, state: Option<Value>) -> Result<Value> {
        let state = state.unwrap_or_default();
        CopilotState::read(&state)?;
        Ok(state)
    }

    fn serialize(&self, record: &UpstreamRecord, secrets: Secrets) -> Result<Serialized> {
        let config = copilot_config(record)?;
        CopilotState::read(&record.state)?;
        if secrets == Secrets::Shown {
            return Ok(Serialized {
                config: config.to_config(),
                state: record.state.clone(),
            });
        }
        let state = match &record.state {
            Value::Null => Value::Null,
            state => {
                let token = state.get("copilotToken").filter(|token| !token.is_null());
                json!({
                    "copilotToken": token.map(|token| json!({ "baseUrl": token["baseUrl"] })),
                    "seat": state.get("seat"),
                    "quotaSnapshot": state.get("quotaSnapshot"),
                })
            }
        };
        Ok(Serialized {
            config: json!({
                "githubHost": config.github_host,
                "user": config.user.to_value(),
                "githubTokenSet": has_secret(&config.github_token),
            }),
            state,
        })
    }

    fn blueprint(&self) -> Serialized {
        Serialized {
            config: json!({
                "githubHost": "github.com",
                "githubToken": "",
                "user": { "login": "", "avatar_url": "", "name": null, "id": 0 },
            }),
            state: Value::Null,
        }
    }

    fn actions(&self) -> Vec<Action> {
        let poll_body = object(vec![
            ("record", upstream_record_envelope()),
            ("deviceCode", string().min_length(1)),
        ]);
        vec![
            Action::new("/oauth/device-login/start", record_only_body(), start),
            Action::new("/oauth/device-login/poll", poll_body, poll),
            Action::new("/quota", record_only_body(), quota),
        ]
    }
}

const WRONG_KIND: &str = "Upstream is not a Copilot upstream";

/// `parseCopilotDraftConfig`.
fn github_host(draft: &Draft) -> Result<String> {
    let host = draft.config.get("githubHost").and_then(Value::as_str);
    let Some(host) = host else {
        bail!("Copilot config must include a GitHub host");
    };
    match normalize_github_host(host) {
        Some(host) => Ok(host),
        None => bail!("GitHub host must be github.com or a tenant hostname ending in .ghe.com"),
    }
}

/// Where the draft goes, and through what.
async fn target(context: &ActionContext, draft: &Draft) -> Result<(String, Arc<dyn Fetcher>)> {
    let host = github_host(draft)?;
    let fetcher = context.fetcher(draft.proxy_fallback_list.as_deref(), None).await?;
    Ok((host, fetcher))
}

async fn start(context: ActionContext, DraftBody { record }: DraftBody) -> ActionResult {
    context.host.check_full_access(&record.id).await?;
    if record.kind != KIND {
        return Err(refused(400, WRONG_KIND));
    }
    let (host, fetcher) = target(&context, &record).await.map_err(|error| refused(400, error))?;
    let codes = start_device_flow(&host, &*fetcher).await;
    codes.map_err(|error| refused(502, error))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PollBody {
    record: Draft,
    device_code: String,
}

/// The dashboard tells the outcomes of a poll by their `status`.
fn failed(status: u16, error: impl ToString) -> ActionFault {
    ActionFault::Refused(status, json!({ "status": "error", "error": error.to_string() }))
}

async fn poll(context: ActionContext, PollBody { record, device_code }: PollBody) -> ActionResult {
    if let Err(fault) = context.host.check_full_access(&record.id).await {
        return Err(match fault {
            ActionFault::Refused(status, body) => failed(status, body["error"].as_str().unwrap_or_default()),
            fault => fault,
        });
    }
    if record.kind != KIND {
        return Err(failed(400, WRONG_KIND));
    }
    let (host, fetcher) = target(&context, &record).await.map_err(|error| failed(400, error))?;
    let flow = poll_device_flow(&host, &device_code, &*fetcher).await;
    let github_token = match flow.map_err(|error| failed(502, error))? {
        DeviceFlow::Granted(token) => token,
        DeviceFlow::Refused { error, description } => {
            return match error.as_str() {
                "authorization_pending" => Ok(json!({ "status": "pending" })),
                "slow_down" => Ok(json!({ "status": "slow_down" })),
                _ => Err(failed(400, description.unwrap_or(error))),
            };
        }
    };
    // The first token of Copilot is got here too, so that requests need not
    // wait for one, and so that an account without Copilot is told at once.
    let user = fetch_user(&host, &github_token, &*fetcher).await;
    let user = user.map_err(|error| failed(502, error))?;
    let exchange = Seat {
        upstream_id: record.id.clone(),
        version: 0,
        github_host: host.clone(),
        github_token: github_token.clone(),
        repo: context.repo.clone(),
        fetcher: fetcher.clone(),
    };
    let token = exchange.exchange().await.map_err(|error| failed(502, error))?;
    let seat = match told_seat(&context, &host, &github_token, &*fetcher).await {
        Ok(seat) => seat,
        // It costs the upstream the name of its plan until the next refresh.
        Err(error) => {
            tracing::warn!("Failed to read the Copilot seat during import: {error:#}");
            Value::Null
        }
    };

    let config = json!({ "githubHost": host, "githubToken": github_token, "user": user });
    let state = |known: &Value| -> Result<Value> {
        let state = CopilotState::read(known)?.with("copilotToken", token.to_value());
        Ok(match seat.is_null() {
            true => state,
            false => CopilotState::read(&state)?.with("seat", seat.clone()),
        })
    };
    let state = if record.is_saved() {
        let stored = context.stored(&record.id).await?;
        let stored = stored.ok_or_else(|| failed(404, "Upstream not found"))?;
        if stored.kind != KIND {
            return Err(failed(400, WRONG_KIND));
        }
        // What is known of another account does not hold for this one.
        let previous = copilot_config(&stored)?;
        let is_same = previous.github_host == host && user.get("id") == Some(&json!(previous.user.id));
        let state = state(if is_same { &stored.state } else { &Value::Null })?;
        let updated_at = date::parse(&stored.updated_at)
            .ok_or_else(|| anyhow::anyhow!("Copilot upstream {} has an invalid updatedAt timestamp", record.id))?;
        let next = UpstreamRecord {
            config: config.clone(),
            state: state.clone(),
            updated_at: iso_string(context.now_ms().max(updated_at + 1)),
            ..stored.record.clone()
        };
        context.host.save_upstream(stored, next).await?;
        state
    } else {
        state(&Value::Null)?
    };
    Ok(json!({ "status": "complete", "user": user, "patch": { "config": config, "state": state } }))
}

/// The plan of the seat as it is stored, `null` if GitHub does not tell it.
async fn told_seat(context: &ActionContext, host: &str, github_token: &str, fetcher: &dyn Fetcher) -> Result<Value> {
    let response = fetch_usage(host, github_token, fetcher).await?;
    if !(200..300).contains(&response.status) {
        return Ok(Value::Null);
    }
    let usage = parse_as_js(&response.body.text().await?)?;
    let now = context.now_ms();
    let seat = read_seat(&usage, now).map(|seat| json!({ "fetchedAt": now, "data": seat }));
    Ok(seat.unwrap_or_default())
}

/// Asks GitHub for the quota of the form's account. Every answer of Copilot
/// states it too, so this is for an upstream without requests yet and for an
/// operator who wants it now. `null` means that GitHub stated none; the
/// dashboard then goes on showing what is stored.
async fn quota(context: ActionContext, DraftBody { record }: DraftBody) -> ActionResult {
    context.host.check_full_access(&record.id).await?;
    if record.kind != KIND {
        return Err(refused(400, WRONG_KIND));
    }
    let host = github_host(&record).map_err(|error| refused(400, error))?;
    let github_token = record.config.get("githubToken").and_then(Value::as_str);
    let Some(github_token) = github_token.filter(|token| !token.is_empty()) else {
        return Err(refused(400, "Copilot upstream has no GitHub token"));
    };
    let fetcher = context.fetcher(record.proxy_fallback_list.as_deref(), None).await;
    let fetcher = fetcher.map_err(|error| refused(400, error))?;

    let asked = fetch_usage(&host, github_token, &*fetcher).await;
    let response = asked.map_err(|error| refused(502, error))?;
    let status = response.status;
    let body = response.body.text().await.map_err(|error| refused(502, error))?;
    if !(200..300).contains(&status) {
        let answered = if matches!(status, 401 | 403) { 502 } else { status };
        return Err(refused(answered, format!("GitHub API error: {status} {body}")));
    }
    let usage = parse_as_js(&body).map_err(|error| refused(502, error))?;
    let now = context.now_ms();
    let snapshot = read_usage(&usage, now).map_err(|error| refused(502, error))?;
    if record.is_saved() {
        let (repo, id) = (&*context.repo, record.id.as_str());
        if let Some(seat) = read_seat(&usage, now)
            && let Err(error) = put_seat(repo, id, seat).await
        {
            tracing::warn!("Failed to persist Copilot seat for {id}: {error:#}");
        }
        if let Some(snapshot) = &snapshot
            && let Err(error) = put_quota(repo, id, snapshot).await
        {
            tracing::warn!("Failed to persist Copilot quota snapshot for {id}: {error:#}");
        }
    }
    Ok(snapshot.map(|snapshot| snapshot.to_value()).unwrap_or_default())
}
