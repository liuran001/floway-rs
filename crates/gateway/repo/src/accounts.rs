//! Sign-in state: sessions, OAuth identities and states, TOTP, recovery codes,
//! passkeys and auth challenges. Port of the matching `Sql*Repo` classes in
//! `gateway/repo/src/sql.ts`.

use floway_gateway_contracts::preferences::{
    UserPreferences, parse_stored_user_preferences, serialize_user_preferences,
};
use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::ctx::Ctx;
use crate::row::Row;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: String,
    pub user_id: i64,
    pub created_at: String,
    pub last_seen_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypass_password_change: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOptions {
    #[serde(default)]
    pub bypass_password_change: Option<bool>,
}

/// As much of an ISO time as names its minute.
const MINUTE: usize = "2026-01-01T00:00".len();

const SESSION_COLUMNS: &str = "id, user_id, created_at, last_seen_at, bypass_password_change";

/// `generateSessionToken`: 32 random bytes as lowercase hex.
pub fn generate_session_token(ctx: &Ctx<'_>) -> String {
    floway_json::encode_hex(&ctx.random_bytes::<32>())
}

pub struct Sessions<'c>(pub(crate) Ctx<'c>);

impl Sessions<'_> {
    pub fn get_by_id_and_touch(&self, id: &str) -> anyhow::Result<Option<Session>> {
        let row = self.0.first(
            &format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?"),
            [id],
            |row| {
                Ok((
                    row.get::<_, String>("id")?,
                    row.get::<_, i64>("user_id")?,
                    row.get::<_, String>("created_at")?,
                    row.get::<_, String>("last_seen_at")?,
                    row.get::<_, i64>("bypass_password_change")?,
                ))
            },
        )?;
        let Some((id, user_id, created_at, last_seen_at, bypass)) = row else {
            return Ok(None);
        };
        let now = self.0.now_iso();
        // Of the page's requests, which arrive together, one a minute is written
        // down: every write waits for the disk and makes the others wait for it.
        if last_seen_at.get(..MINUTE) != now.get(..MINUTE) {
            self.0
                .run("UPDATE sessions SET last_seen_at = ? WHERE id = ?", params![now, id])?;
        }
        Ok(Some(Session {
            id,
            user_id,
            created_at,
            last_seen_at: now,
            bypass_password_change: Some(bypass == 1),
        }))
    }

    pub fn create(&self, user_id: i64, options: Option<&SessionOptions>) -> anyhow::Result<Session> {
        let id = generate_session_token(&self.0);
        let now = self.0.now_iso();
        let bypass = options.and_then(|o| o.bypass_password_change) == Some(true);
        self.0.run(
            &format!("INSERT INTO sessions ({SESSION_COLUMNS}) VALUES (?, ?, ?, ?, ?)"),
            params![id, user_id, now, now, i64::from(bypass)],
        )?;
        Ok(Session {
            id,
            user_id,
            created_at: now.clone(),
            last_seen_at: now,
            bypass_password_change: Some(bypass),
        })
    }

    pub fn delete_by_id(&self, id: &str) -> anyhow::Result<bool> {
        Ok(self.0.run("DELETE FROM sessions WHERE id = ?", [id])? > 0)
    }

    pub fn delete_by_user_id(&self, user_id: i64) -> anyhow::Result<i64> {
        self.0.run("DELETE FROM sessions WHERE user_id = ?", [user_id])
    }

    pub fn delete_by_user_id_except(&self, user_id: i64, except_id: &str) -> anyhow::Result<i64> {
        self.0.run(
            "DELETE FROM sessions WHERE user_id = ? AND id != ?",
            params![user_id, except_id],
        )
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM sessions", [])?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthIdentity {
    pub id: i64,
    pub user_id: i64,
    pub provider: String,
    pub provider_user_id: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthIdentityInput {
    pub user_id: i64,
    pub provider: String,
    pub provider_user_id: String,
    pub created_at: String,
}

const OAUTH_IDENTITY_COLUMNS: &str = "id, user_id, provider, provider_user_id, created_at";

fn to_oauth_identity(row: &Row<'_>) -> rusqlite::Result<OAuthIdentity> {
    Ok(OAuthIdentity {
        id: row.get("id")?,
        user_id: row.get("user_id")?,
        provider: row.get("provider")?,
        provider_user_id: row.get("provider_user_id")?,
        created_at: row.get("created_at")?,
    })
}

pub struct OAuthIdentities<'c>(pub(crate) Ctx<'c>);

impl OAuthIdentities<'_> {
    pub fn find_by_provider_user_id(
        &self,
        provider: &str,
        provider_user_id: &str,
    ) -> anyhow::Result<Option<OAuthIdentity>> {
        self.0.first(
            &format!(
                "SELECT {OAUTH_IDENTITY_COLUMNS} FROM user_oauth_identities WHERE provider = ? AND provider_user_id = ?"
            ),
            [provider, provider_user_id],
            to_oauth_identity,
        )
    }

    pub fn list_by_user_id(&self, user_id: i64) -> anyhow::Result<Vec<OAuthIdentity>> {
        self.0.all(
            &format!("SELECT {OAUTH_IDENTITY_COLUMNS} FROM user_oauth_identities WHERE user_id = ? ORDER BY id"),
            [user_id],
            to_oauth_identity,
        )
    }

    pub fn list_all(&self) -> anyhow::Result<Vec<OAuthIdentity>> {
        self.0.all(
            &format!("SELECT {OAUTH_IDENTITY_COLUMNS} FROM user_oauth_identities ORDER BY id"),
            [],
            to_oauth_identity,
        )
    }

    /// Fails when the provider identity is already linked; login resolves the
    /// existing owner instead of rebinding it.
    pub fn link(&self, input: &OAuthIdentityInput) -> anyhow::Result<OAuthIdentity> {
        self.0
            .first(
                &format!(
                    "INSERT INTO user_oauth_identities (user_id, provider, provider_user_id, created_at)
         VALUES (?, ?, ?, ?)
         RETURNING {OAUTH_IDENTITY_COLUMNS}"
                ),
                params![input.user_id, input.provider, input.provider_user_id, input.created_at],
                to_oauth_identity,
            )?
            .ok_or_else(|| anyhow::anyhow!("link: insert returned no rows"))
    }

    /// Data-transfer restore may re-point an existing provider identity.
    pub fn upsert(&self, input: &OAuthIdentityInput) -> anyhow::Result<OAuthIdentity> {
        self.0
            .first(
                &format!(
                    "INSERT INTO user_oauth_identities (user_id, provider, provider_user_id, created_at)
         VALUES (?, ?, ?, ?)
         ON CONFLICT (provider, provider_user_id) DO UPDATE SET
           user_id = excluded.user_id,
           created_at = excluded.created_at
         RETURNING {OAUTH_IDENTITY_COLUMNS}"
                ),
                params![input.user_id, input.provider, input.provider_user_id, input.created_at],
                to_oauth_identity,
            )?
            .ok_or_else(|| anyhow::anyhow!("upsert: insert returned no rows"))
    }

    pub fn delete_by_user_id(&self, user_id: i64) -> anyhow::Result<()> {
        self.0
            .run("DELETE FROM user_oauth_identities WHERE user_id = ?", [user_id])?;
        Ok(())
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM user_oauth_identities", [])?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthState {
    pub state: String,
    pub provider: String,
    pub redirect_uri: String,
    pub expires_at: String,
    pub created_at: String,
}

fn to_oauth_state(row: &Row<'_>) -> rusqlite::Result<OAuthState> {
    Ok(OAuthState {
        state: row.get("state")?,
        provider: row.get("provider")?,
        redirect_uri: row.get("redirect_uri")?,
        expires_at: row.get("expires_at")?,
        created_at: row.get("created_at")?,
    })
}

pub struct OAuthStates<'c>(pub(crate) Ctx<'c>);

impl OAuthStates<'_> {
    pub fn create(&self, state: &OAuthState) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO oauth_states (state, provider, redirect_uri, expires_at, created_at) VALUES (?, ?, ?, ?, ?)",
            params![
                state.state,
                state.provider,
                state.redirect_uri,
                state.expires_at,
                state.created_at
            ],
        )?;
        Ok(())
    }

    /// Removes and returns the state when it belongs to the provider and has
    /// not expired, in one statement.
    pub fn consume(&self, state: &str, provider: &str, now: &str) -> anyhow::Result<Option<OAuthState>> {
        self.0.first(
            "DELETE FROM oauth_states
         WHERE state = ? AND provider = ? AND expires_at > ?
         RETURNING state, provider, redirect_uri, expires_at, created_at",
            [state, provider, now],
            to_oauth_state,
        )
    }

    pub fn delete_expired(&self, now: &str) -> anyhow::Result<()> {
        self.0.run("DELETE FROM oauth_states WHERE expires_at <= ?", [now])?;
        Ok(())
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM oauth_states", [])?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserTotp {
    pub user_id: i64,
    pub secret: String,
    pub confirmed_at: Option<String>,
    pub last_used_step: i64,
    pub created_at: String,
}

fn to_user_totp(row: &Row<'_>) -> rusqlite::Result<UserTotp> {
    Ok(UserTotp {
        user_id: row.get("user_id")?,
        secret: row.get("secret")?,
        confirmed_at: row.get("confirmed_at")?,
        last_used_step: row.get("last_used_step")?,
        created_at: row.get("created_at")?,
    })
}

pub struct UserTotps<'c>(pub(crate) Ctx<'c>);

impl UserTotps<'_> {
    pub fn get(&self, user_id: i64) -> anyhow::Result<Option<UserTotp>> {
        self.0.first(
            "SELECT user_id, secret, confirmed_at, last_used_step, created_at FROM user_totp WHERE user_id = ?",
            [user_id],
            to_user_totp,
        )
    }

    pub fn list_all(&self) -> anyhow::Result<Vec<UserTotp>> {
        self.0.all(
            "SELECT user_id, secret, confirmed_at, last_used_step, created_at FROM user_totp ORDER BY user_id",
            [],
            to_user_totp,
        )
    }

    pub fn save(&self, totp: &UserTotp) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO user_totp (user_id, secret, confirmed_at, last_used_step, created_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (user_id) DO UPDATE SET
           secret = excluded.secret,
           confirmed_at = excluded.confirmed_at,
           last_used_step = excluded.last_used_step,
           created_at = excluded.created_at",
            params![
                totp.user_id,
                totp.secret,
                totp.confirmed_at,
                totp.last_used_step,
                totp.created_at
            ],
        )?;
        Ok(())
    }

    pub fn delete(&self, user_id: i64) -> anyhow::Result<()> {
        self.0.run("DELETE FROM user_totp WHERE user_id = ?", [user_id])?;
        Ok(())
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM user_totp", [])?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserRecoveryCode {
    pub id: i64,
    pub user_id: i64,
    pub code_hash: String,
    pub used_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserRecoveryCodeInput {
    pub user_id: i64,
    pub code_hash: String,
    pub used_at: Option<String>,
    pub created_at: String,
}

fn to_recovery_code(row: &Row<'_>) -> rusqlite::Result<UserRecoveryCode> {
    Ok(UserRecoveryCode {
        id: row.get("id")?,
        user_id: row.get("user_id")?,
        code_hash: row.get("code_hash")?,
        used_at: row.get("used_at")?,
        created_at: row.get("created_at")?,
    })
}

pub struct UserRecoveryCodes<'c>(pub(crate) Ctx<'c>);

impl UserRecoveryCodes<'_> {
    pub fn list_by_user_id(&self, user_id: i64) -> anyhow::Result<Vec<UserRecoveryCode>> {
        self.0.all(
            "SELECT id, user_id, code_hash, used_at, created_at FROM user_recovery_codes WHERE user_id = ? ORDER BY id",
            [user_id],
            to_recovery_code,
        )
    }

    pub fn list_all(&self) -> anyhow::Result<Vec<UserRecoveryCode>> {
        self.0.all(
            "SELECT id, user_id, code_hash, used_at, created_at FROM user_recovery_codes ORDER BY id",
            [],
            to_recovery_code,
        )
    }

    pub fn replace_for_user(&self, user_id: i64, code_hashes: &[String], created_at: &str) -> anyhow::Result<()> {
        self.0.atomic(|| {
            self.0
                .run("DELETE FROM user_recovery_codes WHERE user_id = ?", [user_id])?;
            for hash in code_hashes {
                self.0.run(
                    "INSERT INTO user_recovery_codes (user_id, code_hash, used_at, created_at) VALUES (?, ?, NULL, ?)",
                    params![user_id, hash, created_at],
                )?;
            }
            Ok(())
        })
    }

    pub fn insert(&self, input: &UserRecoveryCodeInput) -> anyhow::Result<UserRecoveryCode> {
        self.0
            .first(
                "INSERT INTO user_recovery_codes (user_id, code_hash, used_at, created_at)
         VALUES (?, ?, ?, ?)
         RETURNING id, user_id, code_hash, used_at, created_at",
                params![input.user_id, input.code_hash, input.used_at, input.created_at],
                to_recovery_code,
            )?
            .ok_or_else(|| anyhow::anyhow!("insert recovery code: insert returned no rows"))
    }

    pub fn mark_used(&self, id: i64, used_at: &str) -> anyhow::Result<bool> {
        Ok(self.0.run(
            "UPDATE user_recovery_codes SET used_at = ? WHERE id = ? AND used_at IS NULL",
            params![used_at, id],
        )? > 0)
    }

    pub fn delete_by_user_id(&self, user_id: i64) -> anyhow::Result<()> {
        self.0
            .run("DELETE FROM user_recovery_codes WHERE user_id = ?", [user_id])?;
        Ok(())
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM user_recovery_codes", [])?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPasskey {
    pub id: i64,
    pub user_id: i64,
    pub credential_id: String,
    pub public_key: String,
    pub counter: i64,
    pub transports: Option<String>,
    pub aaguid: Option<String>,
    pub name: String,
    pub rp_id: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub deleted_at: Option<String>,
}

/// `UserPasskeyInput`, plus the optional `UserPasskeyRestoreInput` fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPasskeyInput {
    pub user_id: i64,
    pub credential_id: String,
    pub public_key: String,
    pub counter: i64,
    pub transports: Option<String>,
    pub aaguid: Option<String>,
    pub name: String,
    pub rp_id: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<String>,
}

const PASSKEY_COLUMNS: &str = "id, user_id, credential_id, public_key, counter, transports, aaguid, name, rp_id, created_at, last_used_at, deleted_at";

fn to_passkey(row: &Row<'_>) -> rusqlite::Result<UserPasskey> {
    Ok(UserPasskey {
        id: row.get("id")?,
        user_id: row.get("user_id")?,
        credential_id: row.get("credential_id")?,
        public_key: row.get("public_key")?,
        counter: row.get("counter")?,
        transports: row.get("transports")?,
        aaguid: row.get("aaguid")?,
        name: row.get("name")?,
        rp_id: row.get("rp_id")?,
        created_at: row.get("created_at")?,
        last_used_at: row.get("last_used_at")?,
        deleted_at: row.get("deleted_at")?,
    })
}

pub struct UserPasskeys<'c>(pub(crate) Ctx<'c>);

impl UserPasskeys<'_> {
    pub fn list_by_user_id(&self, user_id: i64) -> anyhow::Result<Vec<UserPasskey>> {
        self.0.all(
            &format!(
                "SELECT {PASSKEY_COLUMNS} FROM user_passkeys WHERE user_id = ? AND deleted_at IS NULL ORDER BY id"
            ),
            [user_id],
            to_passkey,
        )
    }

    pub fn find_by_id(&self, id: i64) -> anyhow::Result<Option<UserPasskey>> {
        self.0.first(
            &format!("SELECT {PASSKEY_COLUMNS} FROM user_passkeys WHERE id = ? AND deleted_at IS NULL"),
            [id],
            to_passkey,
        )
    }

    pub fn find_by_credential_id(&self, credential_id: &str) -> anyhow::Result<Option<UserPasskey>> {
        self.0.first(
            &format!("SELECT {PASSKEY_COLUMNS} FROM user_passkeys WHERE credential_id = ? AND deleted_at IS NULL"),
            [credential_id],
            to_passkey,
        )
    }

    pub fn create(&self, input: &UserPasskeyInput) -> anyhow::Result<UserPasskey> {
        self.0
            .first(
                &format!(
                    "INSERT INTO user_passkeys (user_id, credential_id, public_key, counter, transports, aaguid, name, rp_id, created_at, last_used_at, deleted_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL)
         RETURNING {PASSKEY_COLUMNS}"
                ),
                params![
                    input.user_id,
                    input.credential_id,
                    input.public_key,
                    input.counter,
                    input.transports,
                    input.aaguid,
                    input.name,
                    input.rp_id,
                    input.created_at,
                ],
                to_passkey,
            )?
            .ok_or_else(|| anyhow::anyhow!("create passkey: insert returned no rows"))
    }

    pub fn upsert(&self, input: &UserPasskeyInput) -> anyhow::Result<UserPasskey> {
        self.0
            .first(
                &format!(
                    "INSERT INTO user_passkeys (user_id, credential_id, public_key, counter, transports, aaguid, name, rp_id, created_at, last_used_at, deleted_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (credential_id) DO UPDATE SET
           user_id = excluded.user_id,
           public_key = excluded.public_key,
           counter = excluded.counter,
           transports = excluded.transports,
           aaguid = excluded.aaguid,
           name = excluded.name,
           rp_id = excluded.rp_id,
           created_at = excluded.created_at,
           last_used_at = excluded.last_used_at,
           deleted_at = excluded.deleted_at
         RETURNING {PASSKEY_COLUMNS}"
                ),
                params![
                    input.user_id,
                    input.credential_id,
                    input.public_key,
                    input.counter,
                    input.transports,
                    input.aaguid,
                    input.name,
                    input.rp_id,
                    input.created_at,
                    input.last_used_at,
                    input.deleted_at,
                ],
                to_passkey,
            )?
            .ok_or_else(|| anyhow::anyhow!("upsert passkey: write returned no rows"))
    }

    pub fn update_counter(&self, id: i64, counter: i64, last_used_at: &str) -> anyhow::Result<()> {
        self.0.run(
            "UPDATE user_passkeys SET counter = ?, last_used_at = ? WHERE id = ? AND deleted_at IS NULL",
            params![counter, last_used_at, id],
        )?;
        Ok(())
    }

    pub fn delete_by_id(&self, user_id: i64, id: i64) -> anyhow::Result<bool> {
        Ok(self.0.run(
            "UPDATE user_passkeys SET deleted_at = ? WHERE id = ? AND user_id = ? AND deleted_at IS NULL",
            params![self.0.now_iso(), id, user_id],
        )? > 0)
    }

    pub fn delete_by_user_id(&self, user_id: i64) -> anyhow::Result<()> {
        self.0.run(
            "UPDATE user_passkeys SET deleted_at = ? WHERE user_id = ? AND deleted_at IS NULL",
            params![self.0.now_iso(), user_id],
        )?;
        Ok(())
    }

    pub fn list_all(&self) -> anyhow::Result<Vec<UserPasskey>> {
        self.0.all(
            &format!("SELECT {PASSKEY_COLUMNS} FROM user_passkeys ORDER BY id"),
            [],
            to_passkey,
        )
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM user_passkeys", [])?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthChallenge {
    pub challenge_key: String,
    pub kind: String,
    pub user_id: Option<i64>,
    pub payload: String,
    pub expires_at: String,
    pub created_at: String,
    pub attempts: i64,
}

const AUTH_CHALLENGE_COLUMNS: &str = "challenge_key, kind, user_id, payload, expires_at, created_at, attempts";

fn to_auth_challenge(row: &Row<'_>) -> rusqlite::Result<AuthChallenge> {
    Ok(AuthChallenge {
        challenge_key: row.get("challenge_key")?,
        kind: row.get("kind")?,
        user_id: row.get("user_id")?,
        payload: row.get("payload")?,
        expires_at: row.get("expires_at")?,
        created_at: row.get("created_at")?,
        attempts: row.get("attempts")?,
    })
}

pub struct AuthChallenges<'c>(pub(crate) Ctx<'c>);

impl AuthChallenges<'_> {
    pub fn create(&self, challenge: &AuthChallenge) -> anyhow::Result<()> {
        self.0.run(
            &format!("INSERT INTO auth_challenges ({AUTH_CHALLENGE_COLUMNS})\n         VALUES (?, ?, ?, ?, ?, ?, ?)"),
            params![
                challenge.challenge_key,
                challenge.kind,
                challenge.user_id,
                challenge.payload,
                challenge.expires_at,
                challenge.created_at,
                challenge.attempts,
            ],
        )?;
        Ok(())
    }

    pub fn get(&self, challenge_key: &str, kind: &str, now: &str) -> anyhow::Result<Option<AuthChallenge>> {
        self.0.first(
            &format!(
                "SELECT {AUTH_CHALLENGE_COLUMNS}
         FROM auth_challenges
         WHERE challenge_key = ? AND kind = ? AND expires_at > ?"
            ),
            [challenge_key, kind, now],
            to_auth_challenge,
        )
    }

    pub fn delete(&self, challenge_key: &str) -> anyhow::Result<()> {
        self.0
            .run("DELETE FROM auth_challenges WHERE challenge_key = ?", [challenge_key])?;
        Ok(())
    }

    pub fn consume(&self, challenge_key: &str, kind: &str, now: &str) -> anyhow::Result<Option<AuthChallenge>> {
        self.0.first(
            &format!(
                "DELETE FROM auth_challenges
         WHERE challenge_key = ? AND kind = ? AND expires_at > ?
         RETURNING {AUTH_CHALLENGE_COLUMNS}"
            ),
            [challenge_key, kind, now],
            to_auth_challenge,
        )
    }

    pub fn increment_attempts(&self, challenge_key: &str) -> anyhow::Result<i64> {
        Ok(self
            .0
            .first(
                "UPDATE auth_challenges
         SET attempts = attempts + 1
         WHERE challenge_key = ?
         RETURNING attempts",
                [challenge_key],
                |row| row.get::<_, i64>("attempts"),
            )?
            .unwrap_or(0))
    }

    pub fn delete_expired(&self, now: &str) -> anyhow::Result<()> {
        self.0.run("DELETE FROM auth_challenges WHERE expires_at <= ?", [now])?;
        Ok(())
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM auth_challenges", [])?;
        Ok(())
    }
}

/// A stored preferences row and its owner, as `listAll` returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredUserPreferences {
    pub user_id: i64,
    pub preferences: UserPreferences,
}

pub struct UserPreferencesRepo<'c>(pub(crate) Ctx<'c>);

impl UserPreferencesRepo<'_> {
    /// The stored preferences, or the defaults for an account that never
    /// wrote any.
    pub fn get(&self, user_id: i64) -> anyhow::Result<UserPreferences> {
        let row = self.0.first(
            "SELECT preferences_json FROM user_preferences WHERE user_id = ?",
            [user_id],
            |row| row.get::<_, String>("preferences_json"),
        )?;
        Ok(match row {
            None => UserPreferences::default(),
            Some(raw) => parse_stored_user_preferences(&raw, &format!("user_preferences.user_id={user_id}"))?,
        })
    }

    pub fn save(&self, user_id: i64, preferences: &UserPreferences) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO user_preferences (user_id, preferences_json, updated_at)
         VALUES (?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
         ON CONFLICT (user_id) DO UPDATE SET
           preferences_json = excluded.preferences_json,
           updated_at = excluded.updated_at",
            params![user_id, serialize_user_preferences(preferences)],
        )?;
        Ok(())
    }

    pub fn list_all(&self) -> anyhow::Result<Vec<StoredUserPreferences>> {
        let rows = self.0.all(
            "SELECT user_id, preferences_json FROM user_preferences ORDER BY user_id",
            [],
            |row| Ok((row.get::<_, i64>("user_id")?, row.get::<_, String>("preferences_json")?)),
        )?;
        rows.into_iter()
            .map(|(user_id, raw)| {
                Ok(StoredUserPreferences {
                    user_id,
                    preferences: parse_stored_user_preferences(&raw, &format!("user_preferences.user_id={user_id}"))?,
                })
            })
            .collect()
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM user_preferences", [])?;
        Ok(())
    }
}
