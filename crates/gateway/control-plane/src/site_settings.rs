//! Port of `gateway/control-plane/src/site-settings/routes.ts` and of
//! `search-config/routes.ts`.

use std::time::Instant;

use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_repo::settings::{RequestLogSettings, SiteSettings};
use floway_gateway_web_search::config::{load_web_search_config, parse_web_search_config, save_web_search_config};
use floway_gateway_web_search::test_connection;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::http::{Answer, Body, Service, answer, checked, ok, present};
use crate::schemas;

#[derive(Deserialize)]
pub struct SiteSettingsBody {
    site_name: Option<String>,
    #[serde(default, deserialize_with = "present")]
    announcement: Option<Option<String>>,
}

#[derive(Deserialize)]
pub struct RequestLogSettingsBody {
    enabled: bool,
    retention_days: Option<i64>,
    record_ip: bool,
    user_max_range_days: i64,
    user_export_enabled: bool,
}

#[derive(Deserialize)]
pub struct SearchConfigBody(Value);

checked! {
    SiteSettingsBody: schemas::site_settings_body(),
    RequestLogSettingsBody: schemas::request_log_settings_body(),
    SearchConfigBody: schemas::web_search_config(),
}

fn site_wire(settings: &SiteSettings) -> Value {
    json!({ "site_name": settings.site_name, "announcement": settings.announcement })
}

/// Public: the sign-in page shows the name of the site before anyone has
/// signed in.
pub async fn get(State(control_plane): Service) -> Answer {
    let settings = control_plane.call(|repo| Ok(repo.site_settings().get()?));
    ok(&site_wire(&settings.await?))
}

pub async fn put(State(control_plane): Service, Body(body): Body<SiteSettingsBody>) -> Answer {
    let settings = control_plane.call(move |repo| {
        let mut settings = repo.site_settings().get()?;
        settings.site_name = body.site_name;
        if let Some(announcement) = body.announcement {
            settings.announcement = announcement;
        }
        repo.site_settings().save(&settings)?;
        Ok(site_wire(&settings))
    });
    ok(&settings.await?)
}

/// The memory of this process that is in use, where the system tells it.
fn resident_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|line| line.strip_prefix("VmRSS:"))?;
    let kilobytes: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kilobytes * 1024)
}

pub async fn system_status(State(control_plane): Service) -> Answer {
    let started: Instant = control_plane.started;
    let location = control_plane.runtime_location.clone();
    let status = control_plane.call(move |repo| {
        let upstreams = repo.upstreams().list_meta()?;
        let users = repo.users().list()?;
        let keys = repo.api_keys().list()?;
        let logs = repo.site_settings().get()?.request_logs;
        Ok(json!({
            "runtime": {
                "kind": "node",
                "location": location,
                "nodeVersion": null,
                "uptimeSeconds": started.elapsed().as_secs(),
                "memoryRssBytes": resident_bytes(),
                "heapUsedBytes": null,
            },
            "counts": {
                "upstreamsTotal": upstreams.len(),
                "upstreamsEnabled": upstreams.iter().filter(|upstream| upstream.enabled).count(),
                "usersTotal": users.len(),
                "apiKeysActive": keys.iter().filter(|key| key.enabled).count(),
            },
            "requestLogs": {
                "enabled": logs.enabled,
                "retentionDays": logs.retention_days,
                "recordIp": logs.record_ip,
            },
        }))
    });
    ok(&status.await?)
}

fn request_logs_wire(settings: &RequestLogSettings) -> Value {
    json!({
        "enabled": settings.enabled,
        "retention_days": settings.retention_days,
        "record_ip": settings.record_ip,
        "user_max_range_days": settings.user_max_range_days,
        "user_export_enabled": settings.user_export_enabled,
    })
}

pub async fn get_request_logs(State(control_plane): Service) -> Answer {
    let settings = control_plane.call(|repo| Ok(repo.site_settings().get()?));
    ok(&request_logs_wire(&settings.await?.request_logs))
}

pub async fn put_request_logs(State(control_plane): Service, Body(body): Body<RequestLogSettingsBody>) -> Answer {
    let settings = control_plane.call(move |repo| {
        let mut settings = repo.site_settings().get()?;
        settings.request_logs = RequestLogSettings {
            enabled: body.enabled,
            retention_days: body.retention_days,
            record_ip: body.record_ip,
            user_max_range_days: body.user_max_range_days,
            user_export_enabled: body.user_export_enabled,
        };
        repo.site_settings().save(&settings)?;
        Ok(request_logs_wire(&settings.request_logs))
    });
    ok(&settings.await?)
}

pub async fn get_search_config(State(control_plane): Service) -> Answer {
    ok(&load_web_search_config(&control_plane.repo).await?)
}

pub async fn put_search_config(
    State(control_plane): Service,
    Body(SearchConfigBody(config)): Body<SearchConfigBody>,
) -> Answer {
    ok(&save_web_search_config(&control_plane.repo, &config).await??)
}

pub async fn test_search_config(
    State(control_plane): Service,
    Body(SearchConfigBody(config)): Body<SearchConfigBody>,
) -> Answer {
    let config = parse_web_search_config(&config)?;
    let result = test_connection(&config, control_plane.external.clone()).await?;
    let status = if result["ok"] == true {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    answer(status, &result)
}
