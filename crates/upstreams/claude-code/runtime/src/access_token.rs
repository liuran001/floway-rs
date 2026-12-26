//! Access token lease, single-flight refresh, per-upstream refresh 429
//! cooldown, and invalidation for Claude Code accounts. Port of
//! `upstreams/claude-code/runtime/src/access-token.ts`.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context as _, Error, Result};
use floway_http::{Fetcher, HttpHeaders};
use floway_json::date::iso_string;
use floway_protocols::common::BufferedHttpBody;
use floway_upstream_runtime::oauth::{
    OAuthAccount, OAuthAccountState, OAuthFlights, OAuthTokenRateLimitError, OAuthTokenResolution, find_error,
    resolve_oauth_access_token,
};
use floway_upstream_runtime::services::UpstreamRuntimeRepo;
use parking_lot::Mutex;
use serde_json::Value;

use crate::auth::oauth::{
    ClaudeCodeOAuthTokenResponse, SessionTerminatedError, parse_retry_after_ms, refresh_access_token,
};
use crate::state::{
    AccountHealth, ClaudeCodeAccessTokenEntry, ClaudeCodeAccountCredential, TokenKind, read_claude_code_upstream_state,
    replace_sole_account,
};

const REFRESH_SKEW_MS: f64 = 5.0 * 60.0 * 1000.0;
const REFRESH_429_MIN_MS: u64 = 5_000;
const REFRESH_429_MAX_MS: u64 = 300_000;
const REFRESH_429_DEFAULT_MS: u64 = 30_000;

fn is_access_token_fresh(entry: &ClaudeCodeAccessTokenEntry, now_ms: i64) -> bool {
    entry.expires_at > now_ms as f64 + REFRESH_SKEW_MS
}

#[derive(Debug, Clone)]
pub struct ResolvedEntry {
    pub entry: ClaudeCodeAccessTokenEntry,
    pub token_kind: TokenKind,
}

#[derive(Debug, Clone)]
pub struct AccessTokenLease {
    pub entry: ClaudeCodeAccessTokenEntry,
    pub token_kind: TokenKind,
    pub freshly_minted: bool,
}

#[derive(Clone)]
pub struct Holder {
    pub upstream_id: String,
    pub repo: Arc<dyn UpstreamRuntimeRepo>,
    pub fetcher: Arc<dyn Fetcher>,
}

impl Holder {
    /// `invalidateClaudeCodeAccessToken`: compare-and-clear the cached access
    /// token without touching the refresh token.
    pub async fn invalidate(&self, rejected_token: &str) -> Result<()> {
        let rejected = rejected_token.to_owned();
        let clear = move |current: Value, _| {
            let state = read_claude_code_upstream_state(&current)?;
            let stored = state.sole();
            if stored.token_kind != TokenKind::OAuth
                || stored.access_token.as_ref().map(|t| t.token.as_str()) != Some(rejected.as_str())
            {
                return Ok(current);
            }
            let next = replace_sole_account(state, |mut account| {
                account.access_token = None;
                account
            });
            Ok(next.to_value())
        };
        self.repo.save_state(&self.upstream_id, Box::new(clear)).await
    }
}

#[derive(Default)]
pub struct AccessTokens {
    flights: Arc<OAuthFlights<OAuthTokenResolution<ResolvedEntry>>>,
    /// Per-upstream refresh 429 cooldown deadline (unix ms), preventing retry
    /// storms against `/v1/oauth/token` (matching CLIProxyAPI).
    refresh_blocked_until: Arc<Mutex<HashMap<String, i64>>>,
}

impl AccessTokens {
    /// `acquireClaudeCodeAccessTokenLease`.
    pub async fn acquire(
        &self,
        holder: Holder,
        force: bool,
        initial_account: Option<ClaudeCodeAccountCredential>,
    ) -> Result<AccessTokenLease> {
        let key = serde_json::json!(["claude-code", holder.upstream_id]).to_string();
        let account = StoredAccount {
            holder,
            preloaded: Mutex::new(initial_account),
            refresh_blocked_until: self.refresh_blocked_until.clone(),
        };
        let resolved = resolve_oauth_access_token(&self.flights, &key, force, account).await?;
        Ok(AccessTokenLease {
            entry: resolved.entry.entry,
            token_kind: resolved.entry.token_kind,
            freshly_minted: resolved.freshly_minted,
        })
    }
}

struct StoredAccount {
    holder: Holder,
    preloaded: Mutex<Option<ClaudeCodeAccountCredential>>,
    refresh_blocked_until: Arc<Mutex<HashMap<String, i64>>>,
}

type AccountState = OAuthAccountState<ResolvedEntry, ClaudeCodeAccountCredential>;

impl StoredAccount {
    fn to_state(&self, account: ClaudeCodeAccountCredential) -> AccountState {
        let now_ms = self.holder.repo.now_ms();
        let active = account.state == AccountHealth::Active;
        let refresh_token = match account.token_kind {
            TokenKind::OAuth => account.refresh_token.clone(),
            TokenKind::SetupToken => None,
        };
        let access_token_usable = account
            .access_token
            .as_ref()
            .is_some_and(|entry| is_access_token_fresh(entry, now_ms));
        let access_token = account.access_token.clone().map(|entry| ResolvedEntry {
            entry,
            token_kind: account.token_kind,
        });
        OAuthAccountState {
            account,
            active,
            refresh_token,
            access_token,
            access_token_usable,
        }
    }
}

struct MintedTokens {
    response: ClaudeCodeOAuthTokenResponse,
    refresh_token: String,
}

async fn persist_terminal_state(
    repo: &dyn UpstreamRuntimeRepo,
    upstream_id: &str,
    previous_account: &ClaudeCodeAccountCredential,
    reason: &str,
    message: &str,
    oauth_code: Option<&str>,
) -> Result<()> {
    let flipped_at = iso_string(repo.now_ms());
    let msg = message.to_owned();
    let flip = move |current: Value, _| {
        let state = read_claude_code_upstream_state(&current)?;
        let next = replace_sole_account(state, |mut account| {
            account.state = AccountHealth::RefreshFailed;
            account.state_message = Some(msg.clone());
            account.state_updated_at = flipped_at.clone();
            account.access_token = None;
            account
        });
        Ok(next.to_value())
    };
    repo.save_state(upstream_id, Box::new(flip)).await?;
    tracing::warn!(
        upstream_id,
        account_uuid = %previous_account.account_uuid,
        from_state = previous_account.state.as_str(),
        to_state = "refresh_failed",
        reason,
        oauth_code = oauth_code.unwrap_or(""),
        message,
        "claude_code_account_state_flip"
    );
    Ok(())
}

impl OAuthAccount for StoredAccount {
    type Token = ResolvedEntry;
    type Account = ClaudeCodeAccountCredential;
    type Minted = MintedTokens;

    async fn load(&self) -> Result<AccountState> {
        let preloaded = self.preloaded.lock().take();
        let account = match preloaded {
            Some(account) => account,
            None => {
                let stored = self.holder.repo.get_by_id(&self.holder.upstream_id).await?;
                let (record, _) =
                    stored.with_context(|| format!("Claude Code upstream {} not found", self.holder.upstream_id))?;
                read_claude_code_upstream_state(&record.state)?.accounts[0].clone()
            }
        };
        if account.state != AccountHealth::Active {
            return Err(SessionTerminatedError {
                code: account.state.as_str().to_owned(),
                upstream_message: account.state_message.unwrap_or_default(),
            }
            .into());
        }
        Ok(self.to_state(account))
    }

    async fn load_for_recovery(&self) -> Result<Option<AccountState>> {
        let Some((record, _)) = self.holder.repo.get_by_id(&self.holder.upstream_id).await? else {
            return Ok(None);
        };
        let account = read_claude_code_upstream_state(&record.state)?.accounts[0].clone();
        if account.state != AccountHealth::Active || account.token_kind == TokenKind::SetupToken {
            return Ok(None);
        }
        Ok(Some(self.to_state(account)))
    }

    async fn unrefreshable(&self, state: AccountState, _force: bool) -> Result<OAuthTokenResolution<ResolvedEntry>> {
        if let Some(entry) = state.access_token.filter(|_| state.access_token_usable) {
            return Ok(OAuthTokenResolution {
                entry,
                freshly_minted: false,
            });
        }
        let message = "Setup token expired or absent; re-import to recover";
        persist_terminal_state(
            &*self.holder.repo,
            &self.holder.upstream_id,
            &state.account,
            "setup_token_expired",
            message,
            None,
        )
        .await?;
        Err(SessionTerminatedError {
            code: "setup_token_expired".to_owned(),
            upstream_message: message.to_owned(),
        }
        .into())
    }

    async fn mint(&self, refresh_token: &str, _: &AccountState) -> Result<MintedTokens> {
        let now_ms = self.holder.repo.now_ms();
        if let Some(&blocked_until) = self.refresh_blocked_until.lock().get(&self.holder.upstream_id)
            && blocked_until > now_ms
        {
            let retry_secs = ((blocked_until - now_ms) as f64 / 1000.0).ceil().max(1.0) as u64;
            let retry_after = retry_secs.to_string();
            return Err(OAuthTokenRateLimitError::new(
                format!("Claude Code OAuth refresh cooling down for {retry_secs}s"),
                HttpHeaders::new(),
                Some(&retry_after),
                BufferedHttpBody::None,
            )
            .into());
        }

        match refresh_access_token(refresh_token, &*self.holder.fetcher).await {
            Ok(refreshed) => {
                self.refresh_blocked_until.lock().remove(&self.holder.upstream_id);
                // Retain the existing refresh token when Anthropic omits a replacement
                // (matching CLIProxyAPI's refresh semantics).
                let rotated = refreshed
                    .refresh_token
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| refresh_token.to_owned());
                Ok(MintedTokens {
                    response: refreshed,
                    refresh_token: rotated,
                })
            }
            Err(error) => {
                if let Some(limit) = find_error::<OAuthTokenRateLimitError>(&error) {
                    let delay_ms = parse_retry_after_ms(&limit.headers)
                        .unwrap_or(REFRESH_429_DEFAULT_MS)
                        .clamp(REFRESH_429_MIN_MS, REFRESH_429_MAX_MS);
                    let until = self.holder.repo.now_ms() + delay_ms as i64;
                    self.refresh_blocked_until
                        .lock()
                        .insert(self.holder.upstream_id.clone(), until);
                }
                Err(error)
            }
        }
    }

    async fn persist(&self, minted: MintedTokens, state: &AccountState) -> Result<ResolvedEntry> {
        let now_ms = self.holder.repo.now_ms();
        let now = iso_string(now_ms);
        let new_entry = ClaudeCodeAccessTokenEntry {
            token: minted.response.access_token,
            expires_at: now_ms as f64 + minted.response.expires_in * 1000.0,
            refreshed_at: now.clone(),
        };
        let rotated = minted.refresh_token;
        let entry_for_save = new_entry.clone();
        let commit = move |current: Value, _| {
            let state = read_claude_code_upstream_state(&current)?;
            let next = replace_sole_account(state, |mut stored| {
                if stored.token_kind == TokenKind::OAuth {
                    stored.refresh_token = Some(rotated.clone());
                    stored.access_token = Some(entry_for_save.clone());
                }
                stored
            });
            Ok(next.to_value())
        };
        self.holder
            .repo
            .save_state(&self.holder.upstream_id, Box::new(commit))
            .await?;
        tracing::info!(
            upstream_id = %self.holder.upstream_id,
            account_uuid = %state.account.account_uuid,
            expires_in_seconds = minted.response.expires_in,
            refreshed_at = %now,
            "claude_code_refresh_token_rotated"
        );
        Ok(ResolvedEntry {
            entry: new_entry,
            token_kind: TokenKind::OAuth,
        })
    }

    /// Only `invalid_grant` may mean a sibling rotated the refresh token.
    /// <https://github.com/Wei-Shaw/sub2api/blob/85a3b122545a6c914704f716a612aea00c3d7ecd/backend/internal/service/oauth_refresh_api.go#L173-L193>
    fn is_refresh_race(&self, error: &Error) -> bool {
        find_error::<SessionTerminatedError>(error).is_some_and(|err| err.code == "invalid_grant")
    }

    fn on_race_recovered(&self, reread: &AccountState) {
        if let Some(refresh_token) = &reread.refresh_token {
            let prefix: String = refresh_token.chars().take(6).collect();
            tracing::info!(
                upstream_id = %self.holder.upstream_id,
                account_uuid = %reread.account.account_uuid,
                rotated_refresh_token_prefix = %prefix,
                "claude_code_refresh_race_recovered"
            );
        }
    }

    async fn on_refresh_error(&self, error: &Error, state: &AccountState) -> Result<()> {
        if let Some(ended) = find_error::<SessionTerminatedError>(error) {
            persist_terminal_state(
                &*self.holder.repo,
                &self.holder.upstream_id,
                &state.account,
                "oauth_refresh_failed",
                &ended.upstream_message,
                Some(&ended.code),
            )
            .await?;
        }
        Ok(())
    }
}
