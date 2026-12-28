//! Port of `gateway/control-plane/src/proxies`.
//!
//! The URL of a proxy carries its credentials and is given as it is: whoever
//! edits a proxy sends it back.

mod egress_probe;

use std::collections::HashMap;
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use floway_gateway_dial::ProxyEntry;
use floway_gateway_repo::Ctx;
use floway_gateway_repo::proxies::{BackoffRow, ProxyInput, ProxyPatch, ProxyRecord};
use floway_gateway_repo::upstreams::StoredUpstreamMeta;
use floway_gateway_runtime::Caller;
use floway_http::{HttpError, HttpRequest};
use floway_json::string::{trim, truncated};
use floway_proxy::{ProxyConfig, parse_proxy_uri};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::access_control::is_upstream_visible;
use crate::http::{Answer, Body, Fault, Params, Query, Service, bad_request, checked, created, not_found, ok, present};
use crate::schemas;
use crate::shared::ids::short_id;
use crate::upstreams::check_may_create;

#[derive(Deserialize)]
pub struct CreateBody {
    name: String,
    url: String,
    dial_timeout_seconds: Option<i64>,
}

#[derive(Deserialize)]
pub struct UpdateBody {
    name: Option<String>,
    url: Option<String>,
    /// `null` goes back to the default.
    #[serde(default, deserialize_with = "present")]
    dial_timeout_seconds: Option<Option<i64>>,
}

#[derive(Deserialize)]
pub struct TestBody {
    url: String,
    dial_timeout_seconds: Option<u64>,
    anchor: Option<String>,
}

#[derive(Deserialize)]
pub struct ResetBody {
    upstream_id: Option<String>,
}

#[derive(Deserialize)]
pub struct OptionsQuery {
    upstream_id: String,
}

checked! {
    CreateBody: schemas::create_proxy_body(),
    UpdateBody: schemas::update_proxy_body(),
    TestBody: schemas::test_proxy_body(),
    ResetBody: schemas::reset_backoff_body(),
    OptionsQuery: schemas::proxy_options_query(),
}

pub fn proxy_wire(record: &ProxyRecord) -> Value {
    json!({
        "id": record.id,
        "name": record.name,
        "url": record.url,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
        "dial_timeout_seconds": record.dial_timeout_seconds,
    })
}

/// Who an upstream is, for what else names it.
fn identity(upstream: &StoredUpstreamMeta) -> Value {
    json!({ "id": upstream.id, "name": upstream.name, "kind": upstream.kind, "hue": upstream.hue })
}

fn backoffs_wire(repo: Ctx<'_>, rows: &[BackoffRow]) -> Result<Vec<Value>, Fault> {
    let ids: Vec<String> = rows.iter().map(|row| row.upstream_id.clone()).collect();
    let upstreams = repo.upstreams().get_meta_by_ids(&ids)?;
    let upstreams: HashMap<_, _> = upstreams
        .iter()
        .map(|upstream| (upstream.id.as_str(), upstream))
        .collect();
    let wire = |row: &BackoffRow| {
        let id = row.upstream_id.as_str();
        let upstream = upstreams
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("Proxy backoff references missing upstream {id}"))?;
        Ok(json!({
            "proxy_id": row.proxy_id,
            "upstream_id": id,
            "upstream": identity(upstream),
            "fail_count": row.fail_count,
            "expires_at": row.expires_at,
            "last_error": row.last_error,
            "last_error_at": row.last_error_at,
        }))
    };
    rows.iter().map(wire).collect()
}

fn parse_url(url: &str) -> Result<ProxyConfig, Fault> {
    parse_proxy_uri(url).map_err(|error| {
        let message = error.to_string();
        let message = message.strip_prefix("malformed proxy URI: ").unwrap_or(&message);
        bad_request(format!("Invalid proxy URI: {message}"))
    })
}

pub async fn list(State(control_plane): Service) -> Answer {
    let proxies = control_plane.call(|repo| Ok(repo.proxies().list()?));
    ok(&proxies.await?.iter().map(proxy_wire).collect::<Vec<_>>())
}

/// The names of the proxies, for whoever can read an upstream: its
/// configuration has the ids of those that it uses.
pub async fn options(State(control_plane): Service, caller: Caller, Query(query): Query<OptionsQuery>) -> Answer {
    let proxies = control_plane.call(move |repo| {
        if !is_upstream_visible(repo, &caller.user, &query.upstream_id)? {
            return Err(not_found("Upstream not found"));
        }
        Ok(repo.proxies().list()?)
    });
    ok(&proxies.await?.iter().map(option).collect::<Vec<_>>())
}

fn option(proxy: &ProxyRecord) -> Value {
    json!({ "id": proxy.id, "name": proxy.name })
}

/// The same for whoever may add an upstream to the group. Of this server only.
pub async fn options_in_group(State(control_plane): Service, caller: Caller, params: Params) -> Answer {
    let group = params.get("id").to_owned();
    let proxies = control_plane.call(move |repo| {
        check_may_create(repo, &caller, Some(&group))?;
        Ok(repo.proxies().list()?)
    });
    ok(&proxies.await?.iter().map(option).collect::<Vec<_>>())
}

pub async fn create(State(control_plane): Service, Body(body): Body<CreateBody>) -> Answer {
    parse_url(&body.url)?;
    let proxy = control_plane.call(move |repo| {
        let input = ProxyInput {
            id: short_id(&repo, "proxy"),
            name: body.name,
            url: body.url,
            dial_timeout_seconds: body.dial_timeout_seconds,
        };
        Ok(repo.proxies().insert(&input)?)
    });
    created(&proxy_wire(&proxy.await?))
}

pub async fn update(State(control_plane): Service, params: Params, Body(body): Body<UpdateBody>) -> Answer {
    if let Some(url) = &body.url {
        parse_url(url)?;
    }
    let id = params.get("id").to_owned();
    let proxy = control_plane.call(move |repo| {
        let patch = ProxyPatch {
            name: body.name,
            url: body.url,
            dial_timeout_seconds: body.dial_timeout_seconds,
        };
        let patched = repo.proxies().patch(&id, &patch)?;
        let patched = patched.ok_or_else(|| not_found("Proxy not found"))?;
        if patched.url_changed {
            // What failed was the server of the previous URL.
            repo.proxy_backoffs().reset_for_proxy(&id)?;
        }
        Ok(patched.record)
    });
    ok(&proxy_wire(&proxy.await?))
}

/// Refuses while an upstream names the proxy.
pub async fn delete(State(control_plane): Service, params: Params) -> Answer {
    let id = params.get("id").to_owned();
    let deleted = control_plane.call(move |repo| {
        let referencing = repo.proxies().find_upstreams_referencing(&id)?;
        if !referencing.is_empty() {
            let body = json!({ "error": "Proxy is referenced by upstreams", "referencing_upstream_ids": referencing });
            return Err(Fault::Refused(StatusCode::CONFLICT, body));
        }
        if repo.proxies().delete(&id)? {
            Ok(())
        } else {
            Err(not_found("Proxy not found"))
        }
    });
    deleted.await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Asks a service for the address that the proxy goes out with. The URL is the
/// one in the form, which need not be saved.
pub async fn test(State(control_plane): Service, Body(body): Body<TestBody>) -> Answer {
    let anchor = body.anchor.as_deref().unwrap_or("ipify");
    let target = egress_probe::anchor(anchor).ok_or_else(|| anyhow::anyhow!("no such anchor: {anchor}"))?;
    let proxy = ProxyEntry {
        config: parse_url(&body.url)?,
        dial_timeout: body.dial_timeout_seconds.map(Duration::from_secs),
    };
    let request = HttpRequest {
        method: "GET".to_owned(),
        path: "/".to_owned(),
        headers: Vec::new(),
        body: None,
    };
    let failed = |error: String| ok(&json!({ "ok": false, "error": error }));
    let response = match control_plane.dial.transport.proxied(&proxy, &target, &request).await {
        Ok(response) => response,
        Err(HttpError::Dial { stage, message, .. }) => return failed(format!("[{}] {message}", stage.as_str())),
        Err(error) => return Err(error.into()),
    };
    if !(200..300).contains(&response.status) {
        return failed(format!("IP check endpoint returned HTTP {}", response.status));
    }
    let text = response.body.text().await?;
    let text = truncated(&text, 256).unwrap_or(text);
    let address = trim(&text);
    if !egress_probe::is_ip_v4(address) && !egress_probe::is_ip_v6(address) {
        let start = truncated(address, 80).unwrap_or_else(|| address.to_owned());
        return failed(format!("IP check endpoint returned a non-IP response: {start}"));
    }
    if anchor == "ident.me-v6" && !address.contains(':') {
        return failed(format!(
            "IPv6 check returned an IPv4 address ({address}); proxy has no IPv6 connectivity"
        ));
    }
    ok(&json!({ "ok": true, "egress_ip": address }))
}

pub async fn all_backoffs(State(control_plane): Service) -> Answer {
    let rows = control_plane.call(|repo| backoffs_wire(repo, &repo.proxy_backoffs().list_all()?));
    ok(&rows.await?)
}

pub async fn backoffs(State(control_plane): Service, params: Params) -> Answer {
    let id = params.get("id").to_owned();
    let rows = control_plane.call(move |repo| backoffs_wire(repo, &repo.proxy_backoffs().list_for_proxy(&id)?));
    ok(&rows.await?)
}

pub async fn reset_backoffs(State(control_plane): Service, params: Params, Body(body): Body<ResetBody>) -> Answer {
    let id = params.get("id").to_owned();
    let reset = control_plane.call(move |repo| {
        match &body.upstream_id {
            Some(upstream_id) => repo.proxy_backoffs().reset(&id, upstream_id)?,
            None => repo.proxy_backoffs().reset_for_proxy(&id)?,
        }
        Ok(())
    });
    reset.await?;
    crate::http::done()
}
