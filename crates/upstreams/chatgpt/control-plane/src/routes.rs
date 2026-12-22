//! Signing in, importing credentials, refreshing them and redeeming resets of
//! the quota. Port of `upstreams/chatgpt/control-plane/src/routes.ts`.

use std::sync::Arc;

use anyhow::Result;
use floway_http::Fetcher;
use floway_json::date::iso_string;
use floway_schema::{number, object, string, union};
use floway_upstream_chatgpt::auth::import::{import_from_callback, import_from_json, import_from_manual, preview_json};
use floway_upstream_chatgpt::auth::oauth::{SessionTerminatedError, authorize_url};
use floway_upstream_chatgpt::{
    AccessOnlyError, Account, ChatGPTUpstream, Ended, Holder, KIND, Known, OnMissing, ResetRequestError, clear_quota,
    consume_reset_credit, end_account, fetch_reset_credits, record_identity,
};
use floway_upstream_control_plane::actions::{
    Action, ActionContext, ActionFault, ActionResult, Draft, DraftBody, refused,
};
use floway_upstream_control_plane::schemas::{oauth_authorize_url_body, record_only_body, upstream_record_envelope};
use floway_upstream_runtime::oauth::find_error;
use floway_upstream_shared::record::UpstreamRecord;
use serde::Deserialize;
use serde_json::{Map, Value, json};

const WRONG_KIND: &str = "Upstream is not a ChatGPT upstream";

pub fn actions(upstream: &Arc<ChatGPTUpstream>) -> Vec<Action> {
    let text = || string().min_length(1);
    let preview_body = object(vec![("raw_json", text())]);
    // Of what is typed in by hand only the token is needed. The rest is what
    // the tokens do not tell.
    let manual = object(vec![
        ("access_token", text()),
        ("refresh_token", string().nullish()),
        ("id_token", string().nullish()),
        ("account_id", string().nullish()),
        ("email", string().nullish()),
        ("plan_type", string().nullish()),
        ("expires_at", union(vec![number(), string()]).nullish()),
    ]);
    let json = object(vec![
        ("raw_json", text()),
        ("source_index", number().int().non_negative()),
    ]);
    let callback = object(vec![("code", text()), ("verifier", text())]);
    let exchange_body = object(vec![
        ("record", upstream_record_envelope()),
        ("json", json.optional()),
        ("callback", callback.optional()),
        ("manual", manual.optional()),
    ])
    .refine(
        |body| {
            let sources = ["json", "callback", "manual"].iter();
            sources.filter(|source| body.get(source).is_some()).count() == 1
        },
        "Provide exactly one of json, callback, or manual",
    );
    let consume_body = object(vec![
        ("record", upstream_record_envelope()),
        ("credit_id", text()),
        ("idempotency_key", text()),
    ]);
    let (refreshing, listing, consuming) = (upstream.clone(), upstream.clone(), upstream.clone());
    vec![
        Action::new("/import/preview", preview_body, preview),
        Action::new("/import/exchange", exchange_body, exchange),
        Action::new("/oauth/authorize-url", oauth_authorize_url_body(), authorize),
        Action::new("/oauth/refresh", record_only_body(), move |context, body| {
            refresh(refreshing.clone(), context, body)
        }),
        Action::new("/reset-credits", record_only_body(), move |context, body| {
            list_reset_credits(listing.clone(), context, body)
        }),
        Action::new("/reset-credits/consume", consume_body, move |context, body| {
            consume(consuming.clone(), context, body)
        }),
    ]
}

#[derive(Deserialize)]
struct AuthorizeBody {
    record: Draft,
    challenge: String,
    state: String,
}

/// Where to sign in. The browser makes the PKCE pair and keeps the verifier
/// until the code comes back.
async fn authorize(context: ActionContext, body: AuthorizeBody) -> ActionResult {
    context.host.check_full_access(&body.record.id).await?;
    Ok(json!({ "authorize_url": authorize_url(&body.state, &body.challenge) }))
}

#[derive(Deserialize)]
struct PreviewBody {
    raw_json: String,
}

/// The accounts in a document, to choose one of. No upstream is concerned yet.
async fn preview(_: ActionContext, body: PreviewBody) -> ActionResult {
    let candidates = preview_json(&body.raw_json).map_err(|error| refused(400, error))?;
    Ok(json!({ "candidates": candidates }))
}

#[derive(Deserialize)]
struct JsonSource {
    raw_json: String,
    source_index: usize,
}

#[derive(Deserialize)]
struct CallbackSource {
    code: String,
    verifier: String,
}

#[derive(Deserialize)]
struct ExchangeBody {
    record: Draft,
    json: Option<JsonSource>,
    callback: Option<CallbackSource>,
    manual: Option<Map<String, Value>>,
}

/// Makes an account of credentials. That of a saved upstream takes the place
/// of the one there was.
async fn exchange(context: ActionContext, body: ExchangeBody) -> ActionResult {
    let record = body.record;
    context.host.check_full_access(&record.id).await?;
    if record.kind != KIND {
        return Err(refused(400, WRONG_KIND));
    }
    let import = async {
        if let Some(json) = body.json {
            import_from_json(&json.raw_json, json.source_index, context.now_ms())
        } else if let Some(manual) = body.manual {
            import_from_manual(&manual, context.now_ms())
        } else {
            let callback = body.callback;
            let callback = callback.ok_or_else(|| anyhow::anyhow!("The body holds one of the sources"))?;
            // Only this asks OpenAI.
            let list = record.proxy_fallback_list.as_deref();
            let fetcher = context.fetcher(list, Some(&record.id)).await?;
            let now = || context.now_ms();
            import_from_callback(&callback.code, &callback.verifier, &*fetcher, now).await
        }
    };
    let import = import.await.map_err(|error| refused(400, error))?;
    if record.is_saved() {
        let stored = context.stored(&record.id).await?;
        let stored = stored.ok_or_else(|| refused(404, "Upstream not found"))?;
        if stored.kind != KIND {
            return Err(refused(400, WRONG_KIND));
        }
        let next = UpstreamRecord {
            config: import.config.clone(),
            state: import.state.clone(),
            updated_at: iso_string(context.now_ms()),
            ..stored.record.clone()
        };
        context.host.save_upstream(stored, next).await?;
    }
    Ok(json!({ "patch": { "config": import.config, "state": import.state } }))
}

/// Why no token could be had: a status and what the operator reads.
struct Unusable {
    status: u16,
    message: String,
}

impl From<Unusable> for ActionFault {
    fn from(Unusable { status, message }: Unusable) -> Self {
        refused(status, message)
    }
}

impl From<anyhow::Error> for Unusable {
    fn from(error: anyhow::Error) -> Self {
        Self {
            status: 502,
            message: error.to_string(),
        }
    }
}

fn unusable(status: u16, message: impl ToString) -> Unusable {
    Unusable {
        status,
        message: message.to_string(),
    }
}

/// An account of a saved upstream, and what its requests go out with.
struct Access {
    upstream: Arc<ChatGPTUpstream>,
    holder: Holder,
}

impl Access {
    fn new(
        upstream: Arc<ChatGPTUpstream>,
        context: &ActionContext,
        upstream_id: &str,
        account_id: Option<&str>,
        fetcher: Arc<dyn Fetcher>,
    ) -> Self {
        Self {
            upstream,
            holder: Holder {
                upstream_id: upstream_id.to_owned(),
                account_id: account_id.map(str::to_owned),
                repo: context.repo.clone(),
                fetcher,
                on_missing: OnMissing::Ignore,
            },
        }
    }

    /// A token of the account. If OpenAI ended the session, that is stored.
    async fn token(&self, force: bool) -> Result<Result<String, anyhow::Error>> {
        let acquired = self
            .upstream
            .tokens()
            .acquire(self.holder.clone(), force, Known::default());
        let error = match acquired.await {
            Ok(token) => return Ok(Ok(token.entry.token)),
            Err(error) => error,
        };
        if let Some(ended) = find_error::<SessionTerminatedError>(&error) {
            let Holder {
                upstream_id,
                account_id,
                repo,
                on_missing,
                ..
            } = &self.holder;
            let account_id = account_id.as_deref();
            let state = Ended::RefreshFailed;
            end_account(&**repo, upstream_id, account_id, state, &ended.message, *on_missing).await?;
        }
        Ok(Err(error))
    }

    /// `ensureChatGPTControlPlaneAccessToken`.
    async fn usable_token(&self) -> Result<String, Unusable> {
        self.token(false).await?.map_err(|error| match ended_message(&error) {
            Some(message) => unusable(400, message),
            None => error.into(),
        })
    }

    /// `withChatGPTResetAccess`: with another token if OpenAI refuses the one
    /// at hand. A refusal means that nothing was done, so that asking again is
    /// safe; a failure of the network does not.
    async fn ask<T, F>(&self, token: &mut String, operation: impl Fn(String) -> F) -> Result<T, Unusable>
    where
        F: Future<Output = Result<T>>,
    {
        match operation(token.clone()).await {
            Err(error) if find_error::<ResetRequestError>(&error).is_some_and(|error| error.status == 401) => {
                let kept = self.holder.invalidate(token).await?;
                *token = match kept {
                    Some(kept) => kept.token,
                    None => self.usable_token().await?,
                };
                Ok(operation(token.clone()).await?)
            }
            outcome => Ok(outcome?),
        }
    }

    async fn reset_credits(&self, token: &mut String) -> Result<Value, Unusable> {
        let Holder {
            account_id, fetcher, ..
        } = &self.holder;
        let account_id = account_id.as_deref();
        self.ask(token, |token| async move {
            fetch_reset_credits(&token, account_id, &**fetcher).await
        })
        .await
    }
}

/// What an operator is told of a session that OpenAI ended.
fn ended_message(error: &anyhow::Error) -> Option<String> {
    let ended = find_error::<SessionTerminatedError>(error)?;
    let message = &ended.message;
    Some(format!(
        "ChatGPT refresh failed: {message}. Re-run OAuth exchange to recover."
    ))
}

/// Refreshes the token of a saved upstream now. The new refresh token must be
/// stored, as OpenAI ends the old one.
async fn refresh(
    upstream: Arc<ChatGPTUpstream>,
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
    let account = Account::read(&record.state)?;
    if !account.is_active() {
        let health = account.health();
        let problem = format!("ChatGPT upstream is {health}; re-run OAuth exchange to recover");
        return Err(refused(400, problem));
    }
    let fetcher = context.fetcher(record.proxy_fallback_list.as_deref(), Some(&record.id));
    let fetcher = fetcher.await.map_err(|error| refused(400, error))?;
    let access = Access::new(upstream, &context, &record.id, account.id(), fetcher);
    if let Err(error) = access.token(true).await? {
        return Err(match ended_message(&error) {
            Some(message) => refused(400, message),
            None if find_error::<AccessOnlyError>(&error).is_some() => refused(400, error),
            None => refused(502, error),
        });
    }
    match context.stored(&record.id).await? {
        Some(stored) => Ok(json!({ "patch": { "state": stored.state } })),
        None => Err(refused(404, "Upstream not found")),
    }
}

/// `chatgptActionAccess`: the account of the stored upstream and a token.
async fn reset_access(
    upstream: Arc<ChatGPTUpstream>,
    context: &ActionContext,
    record: &Draft,
) -> Result<(Access, String), Unusable> {
    if record.kind != KIND {
        return Err(unusable(400, WRONG_KIND));
    }
    if !record.is_saved() {
        return Err(unusable(400, "ChatGPT reset credits require a persisted upstream"));
    }
    let stored = context.stored(&record.id).await?;
    let stored = stored.ok_or_else(|| unusable(404, "Upstream not found"))?;
    if stored.kind != KIND {
        return Err(unusable(400, WRONG_KIND));
    }
    let identity = record_identity(&stored).map_err(anyhow::Error::from)?;
    let account = Account::read(&stored.state).map_err(anyhow::Error::from)?;
    let account_id = identity.account_id.as_deref();
    if account.id() != account_id {
        let problem = "Configured ChatGPT account is missing from stored state";
        return Err(unusable(400, problem));
    }
    if !account.is_active() {
        let health = account.health();
        let problem = format!("ChatGPT upstream is {health}; re-run OAuth exchange to recover");
        return Err(unusable(400, problem));
    }
    let fetcher = context.fetcher(record.proxy_fallback_list.as_deref(), Some(&record.id));
    let fetcher = fetcher.await.map_err(|error| unusable(400, error))?;
    let access = Access::new(upstream, context, &record.id, account_id, fetcher);
    let token = access.usable_token().await?;
    Ok((access, token))
}

async fn list_reset_credits(
    upstream: Arc<ChatGPTUpstream>,
    context: ActionContext,
    DraftBody { record }: DraftBody,
) -> ActionResult {
    context.host.check_full_access(&record.id).await?;
    let (access, mut token) = reset_access(upstream, &context, &record).await?;
    let credits = access.reset_credits(&mut token).await?;
    Ok(json!({ "reset_credits": credits }))
}

#[derive(Deserialize)]
struct ConsumeBody {
    record: Draft,
    credit_id: String,
    idempotency_key: String,
}

/// Redeems a reset. Once OpenAI took it, what fails afterwards is told beside
/// the outcome: an error could make the caller redeem another.
async fn consume(upstream: Arc<ChatGPTUpstream>, context: ActionContext, body: ConsumeBody) -> ActionResult {
    let ConsumeBody {
        record,
        credit_id,
        idempotency_key,
    } = body;
    context.host.check_full_access(&record.id).await?;
    let (access, mut token) = reset_access(upstream, &context, &record).await?;
    let holder = &access.holder;
    let account_id = holder.account_id.as_deref();
    let (credit_id, idempotency_key, fetcher) = (&credit_id, &idempotency_key, &*holder.fetcher);
    let redeem = access.ask(&mut token, |token| async move {
        consume_reset_credit(credit_id, idempotency_key, &token, account_id, fetcher).await
    });
    let code = redeem.await.map_err(|error| refused(502, error.message))?;

    let mut failures = Vec::new();
    if matches!(code.as_str(), "reset" | "already_redeemed")
        && let Err(error) = clear_quota(&*holder.repo, &holder.upstream_id, account_id).await
    {
        failures.push(error.to_string());
    }
    let credits = match access.reset_credits(&mut token).await {
        Ok(credits) => credits,
        Err(error) => {
            failures.push(error.message);
            Value::Null
        }
    };
    let failures = (!failures.is_empty()).then(|| failures.join("; "));
    Ok(json!({ "outcome": { "code": code }, "reset_credits": credits, "refresh_error": failures }))
}
