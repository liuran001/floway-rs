//! The access tokens of accounts. Port of
//! `upstreams/claude-code/runtime/src/access-token.ts`.

use std::sync::Arc;

use anyhow::{Context as _, Error, Result};
use floway_http::Fetcher;
use floway_json::date::iso_string;
use floway_upstream_runtime::oauth::{
    OAuthAccount, OAuthAccountState, OAuthFlights, OAuthTokenResolution, find_error, resolve_oauth_access_token,
};
use floway_upstream_runtime::services::UpstreamRuntimeRepo;
use parking_lot::Mutex;
use serde_json::Value;

use crate::auth::oauth::{SessionTerminatedError, TokenResponse, refresh_access_token};
use crate::state::{AccessToken, Account};

/// A token this close to its end is not used any more.
const REFRESH_SKEW_MS: f64 = 5.0 * 60.0 * 1000.0;

/// `ClaudeCodeAccessTokenLease`: a token, and whether it is one of OAuth, which
/// can be replaced.
#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub entry: AccessToken,
    pub is_oauth: bool,
}

fn usable_token(account: &Account, now: i64) -> Option<Token> {
    let entry = account.access_token()?;
    (entry.expires_at > now as f64 + REFRESH_SKEW_MS).then(|| Token {
        entry,
        is_oauth: account.is_oauth(),
    })
}

#[derive(Default)]
pub struct AccessTokens(Arc<OAuthFlights<OAuthTokenResolution<Token>>>);

impl AccessTokens {
    /// `acquireClaudeCodeAccessTokenLease`. `force` has a token of OAuth
    /// refreshed that would still do. `known` is the account as the caller just
    /// read it.
    pub async fn acquire(
        &self,
        upstream_id: &str,
        repo: Arc<dyn UpstreamRuntimeRepo>,
        fetcher: Arc<dyn Fetcher>,
        force: bool,
        known: Option<Account>,
    ) -> Result<OAuthTokenResolution<Token>> {
        let usable = known.as_ref().filter(|account| account.is_active() && !force);
        if let Some(entry) = usable.and_then(|account| usable_token(account, repo.now_ms())) {
            return Ok(OAuthTokenResolution {
                entry,
                freshly_minted: false,
            });
        }
        let account = StoredAccount {
            upstream_id: upstream_id.to_owned(),
            repo,
            fetcher,
            known: Mutex::new(known),
        };
        resolve_oauth_access_token(&self.0, upstream_id, force, account).await
    }

    /// `invalidateClaudeCodeAccessToken`. A refusal that comes late leaves a
    /// newer token alone.
    pub async fn invalidate(upstream_id: &str, rejected: &str, repo: &dyn UpstreamRuntimeRepo) -> Result<()> {
        let rejected = rejected.to_owned();
        let forget = move |current: Value, _| {
            let mut account = Account::read(&current)?;
            let is_kept = account.access_token().is_some_and(|entry| entry.token == rejected);
            if !account.is_oauth() || !is_kept {
                return Ok(current);
            }
            account.set("accessToken", Value::Null);
            Ok(account.into_state())
        };
        repo.save_state(upstream_id, Box::new(forget)).await
    }
}

struct StoredAccount {
    upstream_id: String,
    repo: Arc<dyn UpstreamRuntimeRepo>,
    fetcher: Arc<dyn Fetcher>,
    /// What the first look finds.
    known: Mutex<Option<Account>>,
}

type AccountState = OAuthAccountState<Token, Account>;

impl StoredAccount {
    async fn read(&self) -> Result<Option<Account>> {
        let stored = self.repo.get_by_id(&self.upstream_id).await?;
        Ok(match stored {
            Some((record, _)) => Some(Account::read(&record.state)?),
            None => None,
        })
    }

    fn state(&self, account: Account) -> AccountState {
        let usable = usable_token(&account, self.repo.now_ms());
        OAuthAccountState {
            active: account.is_active(),
            refresh_token: account.refresh_token().map(str::to_owned),
            access_token_usable: usable.is_some(),
            access_token: usable,
            account,
        }
    }

    /// `persistTerminalState`.
    async fn end(&self, account: &Account, reason: &str, message: &str, oauth_code: Option<&str>) -> Result<()> {
        let at = iso_string(self.repo.now_ms());
        let own_message = message.to_owned();
        let end = move |current: Value, _| {
            let mut account = Account::read(&current)?;
            account.end(&own_message, &at);
            Ok(account.into_state())
        };
        self.repo.save_state(&self.upstream_id, Box::new(end)).await?;
        tracing::warn!(
            "claude_code_account_state_flip upstream_id={} account_uuid={} from_state={} to_state=refresh_failed \
             reason={reason} oauth_code={} message={message:?}",
            self.upstream_id,
            account.uuid(),
            account.health(),
            oauth_code.unwrap_or("null"),
        );
        Ok(())
    }
}

impl OAuthAccount for StoredAccount {
    type Token = Token;
    type Account = Account;
    type Minted = (TokenResponse, String);

    async fn load(&self) -> Result<AccountState> {
        let known = self.known.lock().take();
        let account = match known {
            Some(account) => account,
            None => {
                let account = self.read().await?;
                account.with_context(|| format!("Claude Code upstream {} not found", self.upstream_id))?
            }
        };
        if !account.is_active() {
            let (code, message) = (account.health().to_owned(), account.message().to_owned());
            return Err(SessionTerminatedError { code, message }.into());
        }
        Ok(self.state(account))
    }

    /// Setup tokens are not refreshed, so there is no race for them to lose.
    async fn load_for_recovery(&self) -> Result<Option<AccountState>> {
        let account = self.read().await?;
        let account = account.filter(|account| account.is_active() && account.is_oauth());
        Ok(account.map(|account| self.state(account)))
    }

    /// A setup token is used until it ends, also when a new one is asked for.
    async fn unrefreshable(&self, state: AccountState, _: bool) -> Result<OAuthTokenResolution<Token>> {
        if let Some(entry) = state.access_token {
            return Ok(OAuthTokenResolution {
                entry,
                freshly_minted: false,
            });
        }
        let message = "Setup token expired or absent; re-import to recover";
        let code = "setup_token_expired";
        self.end(&state.account, code, message, None).await?;
        Err(SessionTerminatedError {
            code: code.to_owned(),
            message: message.to_owned(),
        }
        .into())
    }

    async fn mint(&self, refresh_token: &str, _: &AccountState) -> Result<Self::Minted> {
        let mut minted = refresh_access_token(refresh_token, &*self.fetcher).await?;
        let rotated = minted.refresh_token.take();
        let rotated = rotated.context("Claude Code refresh response missing refresh_token")?;
        Ok((minted, rotated))
    }

    /// Both tokens at once, and beside whatever else is written of the account.
    /// If a setup token was imported in the meantime, it stays.
    async fn persist(&self, (minted, refresh_token): Self::Minted, state: &AccountState) -> Result<Token> {
        let now = self.repo.now_ms();
        let entry = AccessToken {
            token: minted.access_token,
            expires_at: now as f64 + minted.expires_in * 1000.0,
            refreshed_at: iso_string(now),
        };
        let token = entry.to_value();
        let keep = move |current: Value, _| {
            let mut account = Account::read(&current)?;
            if account.is_oauth() {
                account.set("refreshToken", refresh_token.as_str());
                account.set("accessToken", token.clone());
            }
            Ok(account.into_state())
        };
        self.repo.save_state(&self.upstream_id, Box::new(keep)).await?;
        tracing::info!(
            "claude_code_refresh_token_rotated upstream_id={} account_uuid={} expires_in_seconds={} refreshed_at={}",
            self.upstream_id,
            state.account.uuid(),
            minted.expires_in,
            entry.refreshed_at,
        );
        Ok(Token { entry, is_oauth: true })
    }

    /// Only `invalid_grant` may mean that another holder spent the token.
    fn is_refresh_race(&self, error: &Error) -> bool {
        find_error::<SessionTerminatedError>(error).is_some_and(|error| error.code == "invalid_grant")
    }

    fn on_race_recovered(&self, reread: &AccountState) {
        tracing::info!(
            "claude_code_refresh_race_recovered upstream_id={} account_uuid={}",
            self.upstream_id,
            reread.account.uuid(),
        );
    }

    async fn on_refresh_error(&self, error: &Error, state: &AccountState) -> Result<()> {
        let Some(ended) = find_error::<SessionTerminatedError>(error) else {
            return Ok(());
        };
        self.end(
            &state.account,
            "oauth_refresh_failed",
            &ended.message,
            Some(&ended.code),
        )
        .await
    }
}
