//! What was recorded of requests, for the dashboard. Port of
//! `gateway/control-plane/src/dump.ts`.

use std::convert::Infallible;
use std::sync::Arc;

use axum::body::{Body as ResponseBody, Bytes};
use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::response::IntoResponse as _;
use floway_gateway_contracts::dump::{DumpErrorMeta, DumpMetadata, DumpUpstreamRef};
use floway_gateway_dump::{DumpListOptions, SeenUpstreams};
use floway_gateway_runtime::Caller;
use futures_util::StreamExt as _;
use futures_util::stream::{once, unfold};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::access_control::seen_upstream_ids;
use crate::api_keys::owned_key;
use crate::http::{Answer, ControlPlane, Fault, Params, Query, Service, checked, not_found, ok};
use crate::schemas;

const DEFAULT_LIMIT: i64 = 100;

#[derive(Deserialize)]
pub struct ListQuery {
    limit: Option<i64>,
    before: Option<String>,
    q: Option<String>,
    failures: Option<String>,
}

checked! {
    ListQuery: schemas::dump_list_query(),
}

/// The id of an API key of the caller's whose requests are recorded, and the
/// upstreams the caller may know of.
async fn recorded_key(
    control_plane: &ControlPlane,
    caller: Caller,
    params: &Params,
) -> Result<(String, SeenUpstreams), Fault> {
    let id = params.get("keyId").to_owned();
    let found = control_plane.call(move |repo| {
        let key = owned_key(repo, caller.user.id, &id)?;
        Ok((key, seen_upstream_ids(repo, &caller.user)?))
    });
    let (key, seen_upstreams) = found.await?;
    if key.dump_retention_seconds.is_none() {
        return Err(not_found("Request logging is not enabled for this API key."));
    }
    Ok((key.id, seen_upstreams))
}

pub async fn list(
    State(control_plane): Service,
    caller: Caller,
    params: Params,
    Query(query): Query<ListQuery>,
) -> Answer {
    let (key_id, seen_upstreams) = recorded_key(&control_plane, caller, &params).await?;
    let options = DumpListOptions {
        seen_upstreams,
        before: query.before,
        failures: query.failures.as_deref() == Some("true"),
        query: query.q,
        limit: query.limit.unwrap_or(DEFAULT_LIMIT),
    };
    let records = control_plane.dumps.store.list(key_id, options).await?;
    ok(&json!({ "records": records }))
}

pub async fn detail(State(control_plane): Service, caller: Caller, params: Params) -> Answer {
    let (key_id, seen_upstreams) = recorded_key(&control_plane, caller, &params).await?;
    let id = params.get("recordId").to_owned();
    let record = control_plane
        .dumps
        .store
        .open_wire_stream(key_id, id, seen_upstreams)
        .await?;
    let record = record.ok_or_else(|| not_found("Record not found"))?;
    let headers = [(CONTENT_TYPE, "application/json")];
    Ok((headers, ResponseBody::from_stream(record)).into_response())
}

/// What an open dashboard wants to see of what is recorded from now on.
struct Filter {
    failures: bool,
    /// In lower case.
    text: String,
    seen_upstreams: SeenUpstreams,
}

impl Filter {
    /// The dump as whom it is for may see it.
    fn shown(&self, dump: Arc<DumpMetadata>) -> Arc<DumpMetadata> {
        let is_hidden = |upstream: &DumpUpstreamRef| {
            let seen = self.seen_upstreams.as_ref();
            seen.is_some_and(|seen| !seen.contains(&upstream.id))
        };
        match dump.upstream.as_ref().is_some_and(is_hidden) {
            false => dump,
            true => Arc::new(DumpMetadata {
                upstream: None,
                ..DumpMetadata::clone(&dump)
            }),
        }
    }

    fn takes(&self, dump: &DumpMetadata) -> bool {
        let is_failure = dump.persisted.error.is_some() || dump.persisted.status.is_some_and(|status| status >= 400);
        if self.failures && !is_failure {
            return false;
        }
        self.text.is_empty() || searched_text(dump).to_lowercase().contains(&self.text)
    }
}

fn searched_text(dump: &DumpMetadata) -> String {
    let DumpMetadata { persisted, upstream } = dump;
    let error = match &persisted.error {
        Some(DumpErrorMeta::Failed { reason }) => reason,
        Some(DumpErrorMeta::Upstream) => "upstream",
        Some(DumpErrorMeta::Gateway) => "gateway",
        None => "",
    };
    let status = persisted.status.map(|status| status.to_string());
    [
        persisted.id.as_str(),
        &persisted.path,
        persisted.model.as_deref().unwrap_or_default(),
        upstream.as_ref().map_or("", |upstream| &upstream.name),
        status.as_deref().unwrap_or_default(),
        error,
    ]
    .join(" ")
}

fn event(name: &str, data: &impl Serialize) -> serde_json::Result<Bytes> {
    let data = serde_json::to_string(data)?;
    Ok(format!("event: {name}\ndata: {data}\n\n").into())
}

/// The next event for the dashboard. One that cannot be written ends the
/// stream after saying so.
async fn next_event(
    state: Option<(UnboundedReceiver<Arc<DumpMetadata>>, Filter)>,
) -> Option<(Bytes, Option<(UnboundedReceiver<Arc<DumpMetadata>>, Filter)>)> {
    let (mut dumps, filter) = state?;
    loop {
        let dump = filter.shown(dumps.recv().await?);
        if filter.takes(&dump) {
            return match event("appended", &*dump) {
                Ok(event) => Some((event, Some((dumps, filter)))),
                Err(error) => {
                    let message = json!({ "message": error.to_string() });
                    event("error", &message).ok().map(|event| (event, None))
                }
            };
        }
    }
}

/// What is recorded already, and then each request as it is over.
///
/// The key may be a session in the query, as an `EventSource` cannot send
/// headers.
pub async fn stream(
    State(control_plane): Service,
    caller: Caller,
    params: Params,
    Query(query): Query<ListQuery>,
) -> Answer {
    let (key_id, seen_upstreams) = recorded_key(&control_plane, caller, &params).await?;
    let filter = Filter {
        seen_upstreams: seen_upstreams.clone(),
        failures: query.failures.as_deref() == Some("true"),
        text: query.q.as_deref().unwrap_or_default().to_lowercase(),
    };
    // Subscribing first leaves no gap between the two.
    let dumps = control_plane.dumps.broker.subscribe(&key_id);
    let options = DumpListOptions {
        before: None,
        query: query.q,
        failures: filter.failures,
        limit: DEFAULT_LIMIT,
        seen_upstreams,
    };
    let records = control_plane.dumps.store.list(key_id, options).await?;
    let snapshot = event("snapshot", &json!({ "records": records }))?;
    let events = once(async { snapshot }).chain(unfold(Some((dumps, filter)), next_event));
    let headers = [(CONTENT_TYPE, "text/event-stream"), (CACHE_CONTROL, "no-cache")];
    let body = ResponseBody::from_stream(events.map(Ok::<_, Infallible>));
    Ok((headers, body).into_response())
}
