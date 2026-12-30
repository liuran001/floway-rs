//! Control-plane HTTP API. Mirrors `gateway/control-plane` in the Floway
//! TypeScript tree; the routes are those of `gateway/control-plane/src/routes.ts`
//! and, of this server only, those of registration, invitation codes, accounts
//! under others, groups of upstreams, trials of models, their availability and
//! the public leaderboard.

mod access_control;
mod agent_setup;
mod api_keys;
mod auth;
mod client_settings;
mod data_transfer;
mod delegation;
mod dump;
mod groups;
mod http;
mod impact;
mod invitation_codes;
mod leaderboard;
mod model_aliases;
mod model_availability;
mod models;
mod oauth;
mod performance;
mod proxies;
mod request_logs;
pub mod schemas;
mod shared;
mod site_settings;
mod team;
mod upstream_groups;
mod upstreams;
mod usage;
mod users;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::routing::{delete, get, patch, post, put};
use floway_gateway_runtime::auth::control_plane_auth;
use serde_json::{Value, json};

pub use agent_setup::agent_setup_scripts;
pub use http::{ControlPlane, Services, TryModel, admin_only};
pub use leaderboard::LeaderboardUsage;

/// Routes that need no authentication.
fn public_routes() -> Router<ControlPlane> {
    Router::new()
        .route("/api/health", get(health))
        .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }))
        .route("/auth/login", post(auth::login))
        .route("/auth/login/2fa", post(auth::login_two_factor))
        .route("/auth/register", post(invitation_codes::register))
        .route("/auth/reactivate", post(invitation_codes::reactivate))
        .route("/auth/register/oauth", post(oauth::register))
        .route("/auth/passkey/options", post(auth::security::passkey_login_options))
        .route("/auth/passkey/verify", post(auth::security::passkey_login_verify))
        .route("/api/site-settings", get(site_settings::get))
        .route("/api/registration", get(invitation_codes::get_registration))
        .route("/api/oauth/providers", get(oauth::list))
        .route("/api/oauth/{provider}/start", get(oauth::start))
        .route("/api/oauth/{provider}", get(oauth::callback))
}

/// Routes that every signed-in account has.
fn account_routes() -> Router<ControlPlane> {
    Router::new()
        .route("/auth/logout", post(auth::logout))
        .route("/auth/me", get(auth::me))
        .route("/api/runtime-info", get(runtime_info))
        .route("/api/client-settings", get(client_settings::get))
        .route("/api/keys", get(api_keys::list).post(api_keys::create))
        .route("/api/keys/{id}/rotate", post(api_keys::rotate))
        .route("/api/keys/{id}", patch(api_keys::update).delete(api_keys::delete))
        .route("/api/users/me/password", patch(users::change_own_password))
        .route("/api/users/me/security", get(auth::security::own_security))
        .route("/api/users/me/totp/setup", post(auth::security::totp_setup))
        .route("/api/users/me/totp/enable", post(auth::security::totp_enable))
        .route("/api/users/me/totp/disable", post(auth::security::totp_disable))
        .route("/api/users/me/passkeys", get(auth::security::own_passkeys))
        .route(
            "/api/users/me/passkeys/register/options",
            post(auth::security::passkey_register_options),
        )
        .route(
            "/api/users/me/passkeys/register/verify",
            post(auth::security::passkey_register_verify),
        )
        .route(
            "/api/users/me/passkeys/{id}",
            delete(auth::security::delete_own_passkey),
        )
        .route("/api/users/me/preferences", patch(users::update_own_preferences))
        .route("/api/users/me/client-settings", put(client_settings::put_own))
        .route("/api/team", get(team::get))
        .route("/api/team/members/{id}", patch(team::update_member))
        .route("/api/team/groups", post(team::create_group))
        .route(
            "/api/team/groups/{id}",
            patch(team::update_group).delete(team::delete_group),
        )
        .route("/api/team/invitation-codes", post(team::create_code))
        .route(
            "/api/team/invitation-codes/{id}",
            patch(team::update_code).delete(team::delete_code),
        )
        .route("/api/team/invitation-codes/{id}/uses", get(team::list_uses))
        .route("/api/permissions", get(access_control::permissions))
        .route("/api/access-records", get(access_control::list))
        .route("/api/access-resolve", post(access_control::resolve))
        .route("/api/token-usage", get(usage::tokens))
        .route("/api/token-usage/overview", get(usage::overview))
        .route("/api/search-usage", get(usage::web_search))
        .route("/api/performance/overview", get(performance::overview))
        .route("/api/leaderboard", get(leaderboard::get))
        .route(
            "/api/leaderboard/membership",
            put(leaderboard::join).delete(leaderboard::leave),
        )
        .route("/api/upstreams", get(upstreams::list).post(upstreams::create))
        .route("/api/upstreams/blueprint", get(upstreams::blueprint))
        .route("/api/upstream-group-options", get(upstream_groups::options))
        .route(
            "/api/upstream-group-options/{id}/proxies",
            get(proxies::options_in_group),
        )
        .route("/api/upstreams/reorder", post(upstreams::reorder))
        .route("/api/upstreams/{id}", get(upstreams::get).patch(upstreams::update))
        .route("/api/upstreams/{id}/list-models", post(upstreams::list_models))
        .route("/api/upstreams/trial-models", get(upstreams::trial_models))
        .route("/api/upstreams/{id}/trial", post(upstreams::try_model))
        .route("/api/upstream-options", get(upstreams::options))
        .route("/api/upstream-metrics", get(performance::upstream_metrics))
        .route("/api/request-logs", get(request_logs::list))
        .route("/api/request-logs/stats", get(request_logs::stats))
        .route("/api/request-logs/export", get(request_logs::export))
        .route("/api/request-logs/{id}", get(request_logs::detail))
        .route("/api/models", get(models::list))
        .route("/api/models/availability", get(model_availability::overview))
        .route("/api/proxy-options", get(proxies::options))
        .route("/api/dump/keys/{keyId}/records", get(dump::list))
        .route("/api/dump/keys/{keyId}/records/{recordId}", get(dump::detail))
        .route("/api/dump/keys/{keyId}/stream", get(dump::stream))
        .route("/api/setup", post(agent_setup::create).put(agent_setup::update))
        .route("/api/setup/heartbeat", post(agent_setup::heartbeat))
}

/// Routes of administrators.
fn admin_routes() -> Router<ControlPlane> {
    Router::new()
        .route("/api/users", get(users::list).post(users::create))
        .route("/api/user-directory", get(users::directory))
        .route("/api/users/{id}", patch(users::update).delete(users::delete))
        .route("/api/users/{id}/sponsor", put(delegation::put_sponsor))
        .route("/api/users/{id}/move-members", post(delegation::move_members))
        .route("/api/invitation-grants", get(delegation::list_grants))
        .route(
            "/api/invitation-grants/{kind}/{id}",
            put(delegation::put_grant).delete(delegation::delete_grant),
        )
        .route("/api/groups", get(groups::list).post(groups::create))
        .route("/api/groups/{id}", patch(groups::update).delete(groups::delete))
        .route(
            "/api/groups/{id}/members/{userId}",
            put(groups::add_member).delete(groups::remove_member),
        )
        .route("/api/registration", put(invitation_codes::put_registration))
        .route(
            "/api/registration/access",
            get(invitation_codes::get_open_access).put(invitation_codes::put_open_access),
        )
        .route(
            "/api/invitation-codes",
            get(invitation_codes::list).post(invitation_codes::create),
        )
        .route(
            "/api/invitation-codes/{id}",
            patch(invitation_codes::update).delete(invitation_codes::delete),
        )
        .route("/api/invitation-codes/{id}/uses", get(invitation_codes::list_uses))
        .route("/api/access-records", post(access_control::create))
        .route("/api/access-records/reorder", post(access_control::reorder))
        .route(
            "/api/access-records/{id}",
            put(access_control::update).delete(access_control::delete),
        )
        .route("/api/aliases", get(model_aliases::list).post(model_aliases::create))
        .route(
            "/api/aliases/{id}",
            put(model_aliases::update).delete(model_aliases::delete),
        )
        .route("/api/site-settings", put(site_settings::put))
        .route("/api/system/status", get(site_settings::system_status))
        .route(
            "/api/site-settings/request-logs",
            get(site_settings::get_request_logs).put(site_settings::put_request_logs),
        )
        .route("/api/export", get(data_transfer::export))
        .route("/api/import", post(data_transfer::import))
        .route("/api/request-logs/cleanup", post(request_logs::cleanup))
        .route("/api/client-settings/global", put(client_settings::put_global))
        .route(
            "/api/search-config",
            get(site_settings::get_search_config).put(site_settings::put_search_config),
        )
        .route("/api/search-config/test", post(site_settings::test_search_config))
        .route("/api/upstreams/{id}", delete(upstreams::delete))
        .route(
            "/api/upstream-groups",
            get(upstream_groups::list).post(upstream_groups::create),
        )
        .route(
            "/api/upstream-groups/{id}",
            patch(upstream_groups::update).delete(upstream_groups::delete),
        )
        .route(
            "/api/upstream-groups/{id}/members/{upstreamId}",
            put(upstream_groups::add_member),
        )
        .route("/api/proxies", get(proxies::list).post(proxies::create))
        .route("/api/proxies/backoffs", get(proxies::all_backoffs))
        .route("/api/proxies/test", post(proxies::test))
        .route("/api/proxies/{id}/backoffs/reset", post(proxies::reset_backoffs))
        .route("/api/proxies/{id}/backoffs", get(proxies::backoffs))
        .route("/api/proxies/{id}", patch(proxies::update).delete(proxies::delete))
}

/// Every route of the control plane.
pub fn control_plane_routes(control_plane: ControlPlane) -> Router {
    let authenticated = from_fn_with_state(control_plane.auth.clone(), control_plane_auth);
    let account = account_routes().merge(upstreams::action_routes(&control_plane.vendor_control_planes));
    let account = account.route_layer(authenticated.clone());
    let admin = admin_routes()
        .route_layer(from_fn(admin_only))
        .route_layer(authenticated);
    public_routes().merge(account).merge(admin).with_state(control_plane)
}

async fn health() -> axum::Json<Value> {
    axum::Json(json!({ "status": "ok", "service": "floway" }))
}

async fn runtime_info(State(control_plane): http::Service) -> axum::Json<Value> {
    axum::Json(json!({ "kind": "node", "runtimeLocation": control_plane.runtime_location }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Conflicting routes panic when they are put together.
    #[test]
    fn routes_do_not_conflict() {
        let _ = public_routes().merge(account_routes()).merge(admin_routes());
    }
}
