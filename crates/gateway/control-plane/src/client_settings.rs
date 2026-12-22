//! Port of `gateway/control-plane/src/client-settings/routes.ts`.

use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_contracts::client_settings::{ClientSettingsOverrideScope, ClientSettingsOverrides};
use floway_gateway_runtime::{AuthMethod, Caller};
use serde::Deserialize;
use serde_json::json;

use crate::http::{Answer, Body, Service, checked, ok, refused};
use crate::schemas;

const GLOBAL: (ClientSettingsOverrideScope, &str) = (ClientSettingsOverrideScope::Global, "global");

#[derive(Deserialize)]
pub struct Overrides(ClientSettingsOverrides);

checked! { Overrides: schemas::client_settings_overrides_body() }

pub async fn get(State(control_plane): Service, caller: Caller) -> Answer {
    let settings = control_plane.call(move |repo| {
        let own = caller.user.id.to_string();
        let settings = repo.client_settings();
        Ok(json!({
            "global": settings.get(GLOBAL.0, GLOBAL.1)?,
            "user": settings.get(ClientSettingsOverrideScope::User, &own)?,
        }))
    });
    ok(&settings.await?)
}

pub async fn put_global(State(control_plane): Service, Body(Overrides(settings)): Body<Overrides>) -> Answer {
    let answer = json!({ "global": settings });
    let saved = control_plane.call(move |repo| Ok(repo.client_settings().save(GLOBAL.0, GLOBAL.1, &settings)?));
    saved.await?;
    ok(&answer)
}

pub async fn put_own(
    State(control_plane): Service,
    caller: Caller,
    Body(Overrides(settings)): Body<Overrides>,
) -> Answer {
    if caller.method() == AuthMethod::ApiKey {
        return Err(refused(
            StatusCode::UNAUTHORIZED,
            "Client settings require a signed-in dashboard session or admin key",
        ));
    }
    let answer = json!({ "user": settings });
    let saved = control_plane.call(move |repo| {
        let scope = ClientSettingsOverrideScope::User;
        Ok(repo
            .client_settings()
            .save(scope, &caller.user.id.to_string(), &settings)?)
    });
    saved.await?;
    ok(&answer)
}
