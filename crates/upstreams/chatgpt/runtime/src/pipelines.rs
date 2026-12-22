//! Port of `upstreams/chatgpt/runtime/src/pipelines`, but for what the requests
//! look like, which is in [`crate::request`] and [`crate::payload`].

use std::sync::Arc;

use anyhow::{Context as _, Error, Result};
use floway_http::{BoxFuture, HttpHeaders};
use floway_json::string::{trim, truncated};
use floway_json::{Json, JsonObject, ObjectExt as _, Unspiller, json, parse_as_js};
use floway_protocols::common::{BufferedHttpBody, HttpRequestBody};
use floway_upstream_runtime::compose::{send_built, with_model};
use floway_upstream_runtime::oauth::find_error;
use floway_upstream_runtime::ops::{
    self, EventStream, OpenAIResponses, OperationOk, ProtocolOp, ResponsesAction, ResponsesRequest, UpstreamCall,
    UpstreamPipelines, decode_response,
};
use floway_upstream_runtime::responses_session::{SessionCall, manage_responses_session};
use floway_upstream_runtime::responses_turn::{ControlEventHandler, ResponsesTurn, send_responses_turn};
use floway_upstream_runtime::send::{Exchange, read_response, send_http};
use floway_upstream_runtime::services::UpstreamServices;
use floway_upstream_runtime::web_socket::to_web_socket_url;
use floway_upstream_runtime::{OperationError, OutboundHttpRequest, ResponseHead, StreamFailure};
use floway_upstream_shared::record::UpstreamSnapshot;
use futures_util::StreamExt as _;

use crate::access_token::{AccessOnlyError, AccessTokens, Holder, Known, is_usable};
use crate::auth::oauth::SessionTerminatedError;
use crate::config::{Identity, identity_of};
use crate::constants::{
    ALPHA_SEARCH_PATH, BACKEND_BASE, CLI_VERSION, IMAGES_EDITS_PATH, IMAGES_GENERATIONS_PATH, ORIGINATOR,
    RESPONSES_COMPACT_PATH, RESPONSES_PATH, USER_AGENT, WEBSOCKET_MAX_MESSAGE_BYTES_HEADER,
};
use crate::ids;
use crate::models::{plan_supports_images, uses_responses_lite};
use crate::payload::{compact_body, http_body, shape, web_socket_message};
use crate::quota::{Snapshot, put_quota, read_event, read_headers};
use crate::request::{RequestIdentity, ResponsesContext, TURN_METADATA, header, wire_headers};
use crate::responses_lite;
use crate::responses_output::OutputRestorer;
use crate::state::{AccessToken, Account, Ended, OnMissing, Plan, end_account, missing_credential};

type Answer<T> = Exchange<OperationOk<T>>;
type ResponsesCall = UpstreamCall<OpenAIResponses>;

fn refusal(status: u16, kind: &str, message: &str) -> OperationError {
    OperationError::Protocol {
        head: ResponseHead {
            status,
            headers: HttpHeaders::new(),
        },
        error: json!({ "error": json!({ "type": kind, "message": message }) }),
    }
}

/// `chatgptSynthetic503`.
fn unavailable(message: &str) -> OperationError {
    refusal(503, "chatgpt_upstream_unavailable", message)
}

/// `parseChatGPTUpstreamError`: the code of a refusal, if it has one, and why
/// it was made.
fn explained(error: &OperationError) -> (Option<&str>, String) {
    let start = |text: &str| truncated(text, 256).unwrap_or_else(|| text.to_owned());
    let body = match error {
        OperationError::Protocol { error, .. } => error,
        OperationError::Raw { body, .. } => match body {
            BufferedHttpBody::Json(body) => body,
            BufferedHttpBody::Text(text) => return (None, start(text)),
            BufferedHttpBody::Bytes(bytes) => return (None, start(&String::from_utf8_lossy(bytes))),
            BufferedHttpBody::None => return (None, String::new()),
        },
        OperationError::Transport { error, .. } | OperationError::Internal(error) => return (None, error.to_string()),
    };
    fn text<'j>(object: &'j Json, key: &str) -> Option<&'j str> {
        object.get(key).and_then(Json::as_str)
    }
    let (code, message) = match body.get("error") {
        Some(error) if error.as_str().is_some() => (error.as_str(), None),
        Some(error) if error.as_object().is_some() => (text(error, "code"), text(error, "message")),
        _ if text(body, "type") == Some("error") => (text(body, "code"), text(body, "message")),
        _ => (None, None),
    };
    let message = message.or_else(|| text(body, "detail")).or(code);
    let message = message.map_or_else(|| start(&body.stringify().unwrap_or_default()), str::to_owned);
    (code, message)
}

/// `ChatGPTActiveAccount`.
struct ActiveAccount {
    identity: Arc<Identity>,
    account: Account,
}

/// `chatgptLoadAccountStage`. The state is read for every request, as another
/// may have changed it, or an operator.
async fn load_account(
    services: &UpstreamServices,
    upstream: &UpstreamSnapshot,
) -> Result<ActiveAccount, OperationError> {
    let read = async || -> Result<ActiveAccount> {
        let identity = identity_of(upstream)?;
        let id = &upstream.id;
        let stored = services.repo.get_by_id(id).await?;
        let (record, _) = stored.with_context(|| format!("ChatGPT upstream {id} disappeared mid-request"))?;
        let account_id = identity.account_id.as_deref();
        let account = Account::read_of(&record.state, account_id)?;
        let account = account.with_context(|| missing_credential(id, account_id))?;
        Ok(ActiveAccount { identity, account })
    };
    let active = read().await.map_err(OperationError::Internal)?;
    let account = &active.account;
    if !account.is_active() {
        return Err(unavailable(&format!("ChatGPT upstream is {}", account.health())));
    }
    if account.refresh_token().is_none() {
        let problem = AccessOnlyError::of(account.access_token().as_ref(), services.repo.now_ms());
        if let Some(problem) = problem {
            return Err(unavailable(&problem.to_string()));
        }
    }
    Ok(active)
}

/// With what a request is sent.
struct Lease {
    bearer: String,
    account_id: Option<String>,
    /// `None` if nobody told.
    plan: Option<String>,
}

impl Lease {
    fn authorize(&self, headers: &mut HttpHeaders) {
        headers.set_secret("authorization", self.bearer.clone());
        // Without it ChatGPT takes the account of the token.
        if let Some(account_id) = &self.account_id {
            headers.set("chatgpt-account-id", account_id.as_str());
        }
    }
}

/// `chatgptAuthenticateRequestStage`: has `send` send a request, and once more
/// with another token if a kept one was refused.
struct Authentication<'c> {
    tokens: &'c AccessTokens,
    services: &'c UpstreamServices,
    upstream: &'c UpstreamSnapshot,
    active: ActiveAccount,
}

impl Authentication<'_> {
    fn account_id(&self) -> Option<&str> {
        self.active.identity.account_id.as_deref()
    }

    async fn end(&self, ended: Ended, message: &str) -> Result<()> {
        let (repo, id) = (&*self.services.repo, &self.upstream.id);
        end_account(repo, id, self.account_id(), ended, message, OnMissing::Fail).await
    }

    async fn token_failure(&self, error: Error) -> OperationError {
        if let Some(ended) = find_error::<SessionTerminatedError>(&error) {
            return match self.end(Ended::RefreshFailed, &ended.message).await {
                Ok(()) => unavailable(&format!("ChatGPT refresh failed: {}", ended.message)),
                Err(error) => OperationError::Internal(error),
            };
        }
        match find_error::<AccessOnlyError>(&error) {
            Some(problem) => unavailable(&problem.to_string()),
            None => OperationError::from_token_failure(error),
        }
    }

    async fn session_terminated(&self, message: &str) -> OperationError {
        match self.end(Ended::SessionTerminated, message).await {
            Ok(()) => unavailable(&format!("ChatGPT session terminated: {message}")),
            Err(error) => OperationError::Internal(error),
        }
    }

    /// Another token than the one that was refused.
    async fn replace(&self, holder: Holder, refused: &str, plan: Option<&Plan>) -> Result<AccessToken> {
        let sibling = holder.invalidate(refused).await?;
        let now = self.services.repo.now_ms();
        if let Some(sibling) = sibling.filter(|token| is_usable(token, true, now)) {
            return Ok(sibling);
        }
        let known = Known {
            account: None,
            plan: plan.cloned(),
        };
        Ok(self.tokens.acquire(holder, true, known).await?.entry)
    }

    async fn serve<'s, T>(self, send: &(dyn Fn(Lease) -> BoxFuture<'s, Answer<T>> + Sync)) -> Answer<T> {
        let holder = Holder {
            upstream_id: self.upstream.id.clone(),
            account_id: self.active.identity.account_id.clone(),
            repo: self.services.repo.clone(),
            fetcher: self.services.http.fetcher(self.upstream),
            on_missing: OnMissing::Fail,
        };
        let lease = |token: &AccessToken, plan: Option<&Plan>| Lease {
            bearer: format!("Bearer {}", token.token),
            account_id: self.active.identity.account_id.clone(),
            plan: plan.map(|plan| plan.kind.clone()),
        };
        let known = Known {
            account: Some(self.active.account.clone()),
            plan: None,
        };
        let first = match self.tokens.acquire(holder.clone(), false, known).await {
            Ok(first) => first,
            Err(error) => return Exchange::undialed(self.token_failure(error).await),
        };
        let imported = self.active.identity.plan_type.as_ref().map(|kind| Plan {
            kind: kind.clone(),
            observed_at: None,
        });
        let plan = first.entry.plan_observation().or(imported);
        let answer = send(lease(&first.entry, plan.as_ref())).await;
        let refused = answer.outcome.as_ref().err().filter(|error| error.is_unauthorized());
        let Some((code, message)) = refused.map(explained) else {
            return answer;
        };
        if self.active.account.refresh_token().is_none() {
            if let Err(error) = self.end(Ended::SessionTerminated, &message).await {
                tracing::warn!("ChatGPT upstream {} could not be ended: {error:#}", self.upstream.id);
            }
            return answer;
        }
        if code == Some("token_invalidated") {
            return Exchange::undialed(self.session_terminated(&message).await);
        }
        if first.freshly_minted {
            return answer;
        }
        drop(answer);
        let second = match self.replace(holder, &first.entry.token, plan.as_ref()).await {
            Ok(second) => second,
            Err(error) => return Exchange::undialed(self.token_failure(error).await),
        };
        let plan = second.plan_observation().or(plan);
        let answer = send(lease(&second, plan.as_ref())).await;
        let refused = answer.outcome.as_ref().err().filter(|error| error.is_unauthorized());
        if let Some((Some("token_invalidated"), message)) = refused.map(explained) {
            return Exchange::undialed(self.session_terminated(&message).await);
        }
        answer
    }
}

/// `detachChatGPTQuotaPersistence`.
fn keep_quota(services: &UpstreamServices, upstream_id: &str, account_id: Option<&str>, snapshot: Snapshot) {
    let (repo, id, account_id) = (
        services.repo.clone(),
        upstream_id.to_owned(),
        account_id.map(str::to_owned),
    );
    services.background.spawn(async move {
        if let Err(error) = put_quota(&*repo, &id, account_id.as_deref(), snapshot).await {
            let account_id = account_id.as_deref().unwrap_or("null");
            tracing::warn!(
                "ChatGPT quota snapshot persistence failed upstream_id={id} account_id={account_id}: {error:#}"
            );
        }
    });
}

/// `chatgptCaptureQuotaStage`.
fn capture_quota<T>(
    services: &UpstreamServices,
    upstream: &UpstreamSnapshot,
    account_id: Option<&str>,
    answer: Answer<T>,
) -> Answer<T> {
    let (head, is_rate_limited) = match &answer.outcome {
        Ok(ok) => (&ok.head, false),
        Err(OperationError::Protocol { head, .. } | OperationError::Raw { head, .. }) if head.status == 429 => {
            (head, true)
        }
        Err(_) => return answer,
    };
    if let Some(snapshot) = read_headers(&head.headers, is_rate_limited, services.repo.now_ms()) {
        keep_quota(services, &upstream.id, account_id, snapshot);
    }
    answer
}

/// Authorizes and sends what does not depend on the account, for the
/// operations that take one request over HTTP.
async fn serve_built<Op: ProtocolOp>(
    tokens: &AccessTokens,
    call: &UpstreamCall<Op>,
    is_image: bool,
    build: impl FnOnce(&Account) -> Result<OutboundHttpRequest>,
) -> Answer<Op::Response> {
    let (services, upstream) = (&call.services, &*call.upstream);
    let active = match load_account(services, upstream).await {
        Ok(active) => active,
        Err(error) => return Exchange::undialed(error),
    };
    let built = match build(&active.account) {
        Ok(built) => built,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };
    let send = |lease: Lease| -> BoxFuture<'_, Answer<Op::Response>> {
        // `chatgptCheckImagePlanStage`: also after another token told of
        // another plan.
        if is_image && !plan_supports_images(lease.plan.as_deref()) {
            let message = "ChatGPT Free accounts do not provide Codex image tools.";
            let refused = Exchange::undialed(refusal(403, "image_tools_unavailable", message));
            return Box::pin(std::future::ready(refused));
        }
        let mut outbound = built.clone();
        lease.authorize(&mut outbound.headers);
        Box::pin(async move {
            let answer = send_built(call, &call.request, Ok(outbound)).await;
            capture_quota(services, upstream, lease.account_id.as_deref(), answer)
        })
    };
    let authentication = Authentication {
        tokens,
        services,
        upstream,
        active,
    };
    authentication.serve(&send).await
}

fn alpha_search_request(call: &UpstreamCall<ops::AlphaSearch>, account: &Account) -> Result<OutboundHttpRequest> {
    let now = call.services.repo.now_ms();
    let mut payload = call.request.as_object().context("Expected a JSON object")?.clone();
    let id = payload.get("id").and_then(Json::as_str).map(trim);
    let id = id
        .filter(|id| !id.is_empty())
        .map_or_else(|| ids::v7(now), str::to_owned);
    let identity = RequestIdentity {
        installation_id: account.device_id().to_owned(),
        session_id: id.clone(),
        thread_id: id.clone(),
        client_request_id: id.clone(),
        turn_id: ids::v7(now),
        window_id: format!("{id}:0"),
    };
    let mut headers = HttpHeaders::new();
    let own = [("accept", "application/json"), ("content-type", "application/json")];
    wire_headers(
        &mut headers,
        &own,
        &identity,
        header(&call.headers, TURN_METADATA),
        false,
    );
    payload.set("id", id);
    Ok(OutboundHttpRequest {
        url: format!("{BACKEND_BASE}{ALPHA_SEARCH_PATH}"),
        method: "POST",
        headers,
        body: with_model(&payload.into(), &call.model.id)?,
    })
}

/// `buildChatGPTImageHttpRequest`. Codex tells its turn and by what it was
/// started here too.
/// <https://github.com/openai/codex/blob/646f7c0a91b8e327d263335da68ae8ef212895ce/codex-rs/ext/image-generation/src/backend.rs#L81-L89>
fn image_request<Op: ProtocolOp>(call: &UpstreamCall<Op>, path: &str, body: HttpRequestBody) -> OutboundHttpRequest {
    const TURN_ID: &str = "x-codex-image-turn-id";
    let mut headers = HttpHeaders::new();
    headers.append("originator", header(&call.headers, "originator").unwrap_or(ORIGINATOR));
    headers.append("user-agent", USER_AGENT);
    headers.append("version", CLI_VERSION);
    headers.append("accept", "application/json");
    headers.append("content-type", "application/json");
    let turn_id = header(&call.headers, TURN_ID).map(str::to_owned);
    headers.append(TURN_ID, turn_id.unwrap_or_else(|| ids::v7(call.services.repo.now_ms())));
    OutboundHttpRequest {
        url: format!("{BACKEND_BASE}{path}"),
        method: "POST",
        headers,
        body,
    }
}

/// `parseChatGPTWebSocketMaxMessageBytes`.
fn max_message_bytes(headers: &[(String, String)]) -> Option<u64> {
    const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
    let own = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(WEBSOCKET_MAX_MESSAGE_BYTES_HEADER));
    let mut limits = own.filter_map(|(_, value)| {
        // As `parseInt` reads it, up to what is no digit.
        let value = trim(value);
        let digits = value.strip_prefix('+').unwrap_or(value);
        let end = digits.find(|char: char| !char.is_ascii_digit()).unwrap_or(digits.len());
        digits[..end].parse().ok()
    });
    limits.find(|limit| (1..=MAX_SAFE_INTEGER).contains(limit))
}

/// `createChatGPTWebSocketControlEventHandler`: takes what Codex is told beside
/// the response.
/// <https://github.com/openai/codex/blob/bdf9511ddee7a8c9eeaa70f4510b1773ad9f33bd/codex-rs/codex-api/src/endpoint/responses_websocket.rs#L1229-L1262>
fn control_events(services: &UpstreamServices, upstream_id: &str, account_id: Option<&str>) -> ControlEventHandler {
    let services = services.clone();
    let (upstream_id, account_id) = (upstream_id.to_owned(), account_id.map(str::to_owned));
    Box::new(move |event| match event.get("type").and_then(Json::as_str) {
        Some("codex.rate_limits") => {
            let event = event.stringify().ok().and_then(|text| parse_as_js(&text).ok());
            let now = services.repo.now_ms();
            if let Some(snapshot) = event.and_then(|event| read_event(&event, now)) {
                keep_quota(&services, &upstream_id, account_id.as_deref(), snapshot);
            }
            true
        }
        kind => matches!(kind, Some("codex.response.metadata" | "responsesapi.websocket_timing")),
    })
}

fn object(payload: &Json) -> Result<&JsonObject> {
    payload.as_object().context("Expected a JSON object")
}

/// One Responses request of an account, however often it is sent.
struct Responses<'c> {
    call: &'c ResponsesCall,
    account_id: Option<String>,
    context: ResponsesContext,
    payload: Json,
    /// What became items of the input.
    moved: JsonObject,
}

impl<'c> Responses<'c> {
    fn new(call: &'c ResponsesCall, active: &ActiveAccount) -> Result<Self> {
        let services = &call.services;
        let is_lite = uses_responses_lite(&call.model)?;
        let session = services.responses_session.as_ref();
        let context = ResponsesContext::new(
            &call.request,
            &call.headers,
            active.account.device_id(),
            session.map(|session| session.hasher()),
            is_lite,
            services.repo.now_ms(),
        )?;
        let mut payload = shape(object(&call.request.payload)?, is_lite);
        let mut moved = JsonObject::new();
        if is_lite {
            // `chatgptOpenAIResponsesLiteMembraneStage`.
            let mut files = Unspiller::new(&services.files);
            for key in ["instructions", "tools"] {
                if let Some(value) = payload.get_mut(key).filter(|value| value.contains_lazy_text()) {
                    *value = files.all(value)?;
                }
            }
            (payload, moved) = responses_lite::encode(&payload, &context.identity.thread_id)?;
        }
        Ok(Self {
            call,
            account_id: active.identity.account_id.clone(),
            context,
            payload: payload.into(),
            moved,
        })
    }

    async fn send(&self, lease: &Lease) -> Answer<EventStream> {
        let call = self.call;
        let answer = if call.request.action == ResponsesAction::Compact {
            self.over_http(self.payload.clone(), lease).await
        } else {
            let scope_key = Json::array(vec![
                self.account_id.as_deref().map_or(Json::Null, Json::from),
                self.context.is_lite.into(),
            ]);
            manage_responses_session(SessionCall {
                services: &call.services,
                upstream: &call.upstream,
                model: &call.model,
                payload: &self.payload,
                retention_seconds: 0,
                scope_key: scope_key.stringify().expect("an id is no spilled text"),
                allows_web_socket: true,
                send_http: &|payload| Box::pin(async move { restored(self.over_http(payload, lease).await) }),
                send_web_socket: &|payload, connection_key| {
                    Box::pin(async move { restored(self.over_web_socket(&payload, &connection_key, lease).await) })
                },
            })
            .await
        };
        capture_quota(&call.services, &call.upstream, self.account_id.as_deref(), answer)
    }

    async fn over_http(&self, payload: Json, lease: &Lease) -> Answer<EventStream> {
        let (call, context) = (self.call, &self.context);
        let request = ResponsesRequest {
            payload,
            action: call.request.action,
        };
        let model = &call.model.id;
        let is_compact = request.action == ResponsesAction::Compact;
        let (path, accept) = match is_compact {
            true => (RESPONSES_COMPACT_PATH, "application/json"),
            false => (RESPONSES_PATH, "text/event-stream"),
        };
        let body = object(&request.payload).map(|payload| match is_compact {
            true => compact_body(payload, model),
            false => http_body(payload, model, context),
        });
        let body = match body {
            Ok(body) => HttpRequestBody::Json(body),
            Err(error) => return Exchange::undialed(OperationError::Internal(error)),
        };
        let mut headers = HttpHeaders::new();
        lease.authorize(&mut headers);
        context.http_headers(&mut headers, accept);
        let outbound = OutboundHttpRequest {
            url: format!("{BACKEND_BASE}{path}"),
            method: "POST",
            headers,
            body,
        };
        let sent = send_http(&call.services, &call.upstream, outbound).await;
        let outcome = match sent.outcome {
            Ok(mut raw) => {
                // `chatgptOpenAIResponsesEnsureSseContentTypeStage`: ChatGPT may
                // leave out what it sends.
                let told = raw.head.headers.get("content-type").map(trim);
                if !is_compact && raw.head.is_success() && told.is_none_or(str::is_empty) {
                    raw.head.headers.set("content-type", "text/event-stream");
                }
                let framed = read_response(raw).await;
                framed.and_then(|framed| decode_response::<OpenAIResponses>(&request, &call.model, framed))
            }
            Err(error) => Err(error),
        };
        Exchange {
            outcome,
            dial_started_at: sent.dial_started_at,
        }
    }

    async fn over_web_socket(&self, payload: &Json, connection_key: &str, lease: &Lease) -> Answer<EventStream> {
        let (services, upstream) = (&self.call.services, &self.call.upstream);
        let turn = || -> Result<_> {
            let mut headers = HttpHeaders::new();
            lease.authorize(&mut headers);
            self.context.web_socket_headers(&mut headers);
            let slot = services
                .web_sockets
                .as_ref()
                .context("No WebSocket slot for the call")?;
            let turn = ResponsesTurn {
                connection_key,
                url: to_web_socket_url(&format!("{BACKEND_BASE}{RESPONSES_PATH}"))?,
                headers,
                message: web_socket_message(object(payload)?, &self.call.model.id, &self.context),
                max_message_bytes: Some(max_message_bytes),
                control_events: Some(control_events(services, &upstream.id, self.account_id.as_deref())),
                can_interrupt: true,
            };
            Ok((turn, slot))
        };
        match turn() {
            Ok((turn, slot)) => send_responses_turn(services, slot, upstream, turn).await,
            Err(error) => Exchange::undialed(OperationError::Internal(error)),
        }
    }
}

/// Has every event of an answer go through `change`.
fn with_events(
    answer: Answer<EventStream>,
    mut change: impl FnMut(Json) -> Result<Json> + Send + 'static,
) -> Answer<EventStream> {
    let changed = move |ok: OperationOk<EventStream>| OperationOk {
        head: ok.head,
        body: Box::pin(
            ok.body
                .map(move |event| change(event?).map_err(StreamFailure::Internal)),
        ) as EventStream,
    };
    Exchange {
        outcome: answer.outcome.map(changed),
        dial_started_at: answer.dial_started_at,
    }
}

/// `chatgptOpenAIResponsesRestoreResponsesOutputStage`.
fn restored(answer: Answer<EventStream>) -> Answer<EventStream> {
    let mut restorer = OutputRestorer::default();
    with_events(answer, move |event| restorer.restore(event))
}

async fn serve_responses(tokens: &AccessTokens, call: &ResponsesCall) -> Answer<EventStream> {
    let (services, upstream) = (&call.services, &*call.upstream);
    let active = match load_account(services, upstream).await {
        Ok(active) => active,
        Err(error) => return Exchange::undialed(error),
    };
    let request = match Responses::new(call, &active) {
        Ok(request) => request,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };
    let authentication = Authentication {
        tokens,
        services,
        upstream,
        active,
    };
    let send = |lease: Lease| -> BoxFuture<'_, Answer<EventStream>> {
        let request = &request;
        Box::pin(async move { request.send(&lease).await })
    };
    let answer = authentication.serve(&send).await;
    // The answer to a compaction does not state them.
    if request.moved.is_empty() || call.request.action == ResponsesAction::Compact {
        return answer;
    }
    let moved = request.moved.clone();
    with_events(answer, move |event| Ok(responses_lite::project_moved(event, &moved)))
}

/// `chatgptPipelines`.
pub fn chatgpt_pipelines(tokens: &Arc<AccessTokens>) -> UpstreamPipelines {
    let [responses, search, generations, edits] = std::array::from_fn(|_| tokens.clone());
    UpstreamPipelines {
        openai_responses: Some(Arc::new(move |call: ResponsesCall| {
            let tokens = responses.clone();
            Box::pin(async move { serve_responses(&tokens, &call).await })
        })),
        alpha_search: Some(Arc::new(move |call: UpstreamCall<ops::AlphaSearch>| {
            let tokens = search.clone();
            Box::pin(
                async move { serve_built(&tokens, &call, false, |account| alpha_search_request(&call, account)).await },
            )
        })),
        openai_images_generations: Some(Arc::new(move |call: UpstreamCall<ops::OpenAIImagesGenerations>| {
            let tokens = generations.clone();
            Box::pin(async move {
                let build = |_: &Account| {
                    let body = with_model(&call.request, &call.model.id)?;
                    Ok(image_request(&call, IMAGES_GENERATIONS_PATH, body))
                };
                serve_built(&tokens, &call, true, build).await
            })
        })),
        openai_images_edits: Some(Arc::new(move |call: UpstreamCall<ops::OpenAIImagesEdits>| {
            let tokens = edits.clone();
            Box::pin(async move {
                let build = |_: &Account| {
                    let body = call.request.serialize_json(&call.model.id);
                    Ok(image_request(&call, IMAGES_EDITS_PATH, HttpRequestBody::Json(body)))
                };
                serve_built(&tokens, &call, true, build).await
            })
        })),
        ..UpstreamPipelines::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_limit_of_messages() {
        let headers = |values: &[&str]| -> Vec<(String, String)> {
            let name = WEBSOCKET_MAX_MESSAGE_BYTES_HEADER.to_uppercase();
            values.iter().map(|value| (name.clone(), (*value).to_owned())).collect()
        };
        assert_eq!(max_message_bytes(&headers(&["none", " 1024 bytes", "7"])), Some(1024));
        assert_eq!(max_message_bytes(&headers(&["0", "-1", "9007199254740992"])), None);
        assert_eq!(max_message_bytes(&[]), None);
    }

    #[test]
    fn explains_refusals() {
        let of = |body: BufferedHttpBody| OperationError::Raw {
            head: ResponseHead {
                status: 401,
                headers: HttpHeaders::new(),
            },
            body,
        };
        let json = |text: &str| of(BufferedHttpBody::Json(floway_json::parse(text).unwrap()));
        let invalidated = json(r#"{"error":{"code":"token_invalidated","message":"Gone"}}"#);
        assert_eq!(explained(&invalidated), (Some("token_invalidated"), "Gone".to_owned()));
        let short = json(r#"{"error":"token_expired","detail":"Sign in"}"#);
        assert_eq!(explained(&short), (Some("token_expired"), "Sign in".to_owned()));
        assert_eq!(explained(&json("[1]")), (None, "[1]".to_owned()));
        let long = of(BufferedHttpBody::Text("x".repeat(300)));
        assert_eq!(explained(&long), (None, "x".repeat(256)));
    }
}
