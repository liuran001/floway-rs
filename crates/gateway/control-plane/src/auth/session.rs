//! Port of `gateway/control-plane/src/auth/session.ts`.

use floway_gateway_repo::Ctx;
use floway_gateway_repo::accounts::AuthChallenge;
use floway_gateway_repo::users::User;
use floway_json::date::iso_string;
use serde_json::{Value, json};

use crate::access_control::permission_view::can_view_permissions;
use crate::access_control::upstream_edit::can_view_upstreams;
use crate::shared::ids::random_token;
use crate::team::has_team;
use crate::users::wire::{SessionCapabilities, SessionWire};

pub const CHALLENGE_TTL_MS: i64 = 5 * 60_000;
pub const MAX_TWO_FACTOR_ATTEMPTS: i64 = 5;

pub fn session_wire(repo: Ctx<'_>, user: &User) -> anyhow::Result<SessionWire> {
    let capabilities = SessionCapabilities {
        can_view_permissions: can_view_permissions(repo, user)?,
        can_view_upstreams: can_view_upstreams(repo, user)?,
        can_manage_team: has_team(repo, user)?,
    };
    let preferences = repo.user_preferences().get(user.id)?;
    Ok(SessionWire::new(user, preferences, capabilities))
}

pub fn issue_session_response(repo: Ctx<'_>, user: &User) -> anyhow::Result<Value> {
    let session = repo.sessions().create(user.id, None)?;
    Ok(json!({ "token": session.id, "user": session_wire(repo, user)? }))
}

fn create_two_factor_challenge(repo: Ctx<'_>, user: &User) -> anyhow::Result<Value> {
    let now = repo.now_ms();
    let challenge_token = random_token(&repo);
    let challenges = repo.auth_challenges();
    challenges.delete_expired(&iso_string(now))?;
    challenges.create(&AuthChallenge {
        challenge_key: challenge_token.clone(),
        kind: "login-2fa".into(),
        user_id: Some(user.id),
        payload: json!({ "userId": user.id }).to_string(),
        expires_at: iso_string(now + CHALLENGE_TTL_MS),
        created_at: iso_string(now),
        attempts: 0,
    })?;
    Ok(json!({ "requiresTwoFactor": true, "challengeToken": challenge_token }))
}

/// A session, or the challenge that comes before one for a user with
/// two-factor authentication.
pub fn complete_login_response(repo: Ctx<'_>, user: &User, skip_two_factor: bool) -> anyhow::Result<Value> {
    let totp = if skip_two_factor {
        None
    } else {
        repo.user_totp().get(user.id)?
    };
    if totp.is_some_and(|totp| totp.confirmed_at.is_some()) {
        return create_two_factor_challenge(repo, user);
    }
    issue_session_response(repo, user)
}
