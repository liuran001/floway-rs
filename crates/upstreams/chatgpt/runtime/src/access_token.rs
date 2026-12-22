//! The access tokens of accounts. Port of
//! `upstreams/chatgpt/runtime/src/access-token.ts`.

use std::sync::Arc;

use anyhow::{Context as _, Error, Result, bail};
use floway_http::Fetcher;
use floway_json::date::{self, iso_string};
use floway_upstream_runtime::oauth::{
    OAuthAccount, OAuthAccountState, OAuthFlights, OAuthTokenResolution, find_error, resolve_oauth_access_token,
};
use floway_upstream_runtime::services::UpstreamRuntimeRepo;
use floway_upstream_shared::record::UpstreamGoneError;
use parking_lot::Mutex;
use serde_json::Value;

use crate::auth::jwt::id_token_plan;
use crate::auth::oauth::{SessionTerminatedError, refresh_access_token};
use crate::state::{AccessToken, Account, OnMissing, Plan, persist_refresh_token};

/// `ChatGPTAccessOnlyCredentialError`: an access token that cannot be used, of
/// an account without a refresh token. Only another import helps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AccessOnlyError {
    #[error("ChatGPT access-only credentials cannot be refreshed; re-import the credential")]
    Refused,
    #[error("ChatGPT access token has expired and cannot be refreshed; re-import the credential")]
    Expired,
    #[error("ChatGPT access-only credential has no usable access token; re-import the credential")]
    Missing,
}

impl AccessOnlyError {
    /// Why `token`, the only one there is to an account, cannot be used at
    /// `now`.
    pub fn of(token: Option<&AccessToken>, now: i64) -> Option<Self> {
        match token {
            None => Some(Self::Missing),
            Some(token) if is_usable(token, false, now) => None,
            Some(_) => Some(Self::Expired),
        }
    }
}

/// `REFRESH_SKEW_MS`: a token this close to its end is not used any more if it
/// can be replaced.
const REFRESH_SKEW_MS: f64 = 5.0 * 60.0 * 1000.0;

/// `isChatGPTAccessTokenUsable`. A token whose end is not known is used if
/// there is no other to be had.
pub fn is_usable(token: &AccessToken, is_renewable: bool, now: i64) -> bool {
    let skew = if is_renewable { REFRESH_SKEW_MS } else { 0.0 };
    token.expires_at.map_or(!is_renewable, |at| at > now as f64 + skew)
}

/// `latestPlanObservation`: of equally old ones the first.
fn latest_plan(plans: [Option<Plan>; 3]) -> Option<Plan> {
    let at = |plan: &Plan| plan.observed_at.as_deref().and_then(date::parse).unwrap_or(i64::MIN);
    let later = |latest: Plan, other: Plan| if at(&other) > at(&latest) { other } else { latest };
    plans.into_iter().flatten().reduce(later)
}

/// `mergeChatGPTAccessTokenEntry`: the newer token, with the plan that was told
/// last.
fn merged(incoming: &AccessToken, current: Option<AccessToken>, known: Option<Plan>) -> AccessToken {
    let plans = [
        incoming.plan_observation(),
        current.as_ref().and_then(AccessToken::plan_observation),
        known,
    ];
    let at = |token: &AccessToken| date::parse(&token.refreshed_at);
    let newer = current.filter(|current| at(current).is_some() && at(current) >= at(incoming));
    AccessToken {
        plan: latest_plan(plans),
        ..newer.unwrap_or_else(|| incoming.clone())
    }
}

/// Whose token it is, and by what it is refreshed.
#[derive(Clone)]
pub struct Holder {
    pub upstream_id: String,
    pub account_id: Option<String>,
    pub repo: Arc<dyn UpstreamRuntimeRepo>,
    /// Outside of any request's record, as tokens are secrets.
    pub fetcher: Arc<dyn Fetcher>,
    pub on_missing: OnMissing,
}

/// What the caller knows already.
#[derive(Default)]
pub struct Known {
    /// The account as it was just read.
    pub account: Option<Account>,
    /// For a new token that does not tell the plan.
    pub plan: Option<Plan>,
}

#[derive(Default)]
pub struct AccessTokens(Arc<OAuthFlights<OAuthTokenResolution<AccessToken>>>);

impl AccessTokens {
    /// `acquireChatGPTAccessTokenLease`. `force` has a token refreshed that
    /// would still do.
    pub async fn acquire(
        &self,
        holder: Holder,
        force: bool,
        known: Known,
    ) -> Result<OAuthTokenResolution<AccessToken>> {
        let now = holder.repo.now_ms();
        let usable = known.account.as_ref().filter(|_| !force).and_then(|account| {
            let token = account.access_token()?;
            is_usable(&token, account.refresh_token().is_some(), now).then_some(token)
        });
        if let Some(entry) = usable {
            return Ok(OAuthTokenResolution {
                entry,
                freshly_minted: false,
            });
        }
        let key = serde_json::json!(["chatgpt", holder.upstream_id, holder.account_id]).to_string();
        let account = StoredAccount {
            holder,
            known: Mutex::new(known.account),
            plan: known.plan,
        };
        resolve_oauth_access_token(&self.0, &key, force, account).await
    }
}

impl Holder {
    async fn read(&self) -> Result<Option<Account>> {
        let stored = self.repo.get_by_id(&self.upstream_id).await?;
        let stored = stored.with_context(|| format!("ChatGPT upstream {} not found", self.upstream_id))?;
        Ok(Account::read_of(&stored.0.state, self.account_id.as_deref())?)
    }

    fn shown_account(&self) -> &str {
        self.account_id.as_deref().unwrap_or("null")
    }

    /// `invalidateChatGPTAccessToken`: forgets the token that was refused,
    /// unless another was made in the meantime. That one is returned.
    pub async fn invalidate(&self, rejected: &str) -> Result<Option<AccessToken>> {
        let retained = Arc::new(Mutex::new(None));
        let (holder, rejected, found) = (self.clone(), rejected.to_owned(), retained.clone());
        let forget = move |current: Value, _| {
            *found.lock() = None;
            let Some(mut account) = Account::read_of(&current, holder.account_id.as_deref())? else {
                bail!(
                    "invalidateChatGPTAccessToken: ChatGPT account {} not found in upstream {}",
                    holder.shown_account(),
                    holder.upstream_id
                );
            };
            match account.access_token() {
                None => return Ok(current),
                Some(entry) if entry.token != rejected => {
                    *found.lock() = Some(entry);
                    return Ok(current);
                }
                Some(_) => account.set("accessToken", Value::Null),
            }
            Ok(account.into_state())
        };
        self.repo.save_state(&self.upstream_id, Box::new(forget)).await?;
        let retained = retained.lock().take();
        Ok(retained)
    }

    /// `persistAccessToken`: keeps a new token, and returns what is kept then.
    /// Without the upstream there is nothing to keep it for, which is no reason
    /// to fail the request.
    async fn persist(&self, minted: AccessToken, known: Option<Plan>) -> Result<AccessToken> {
        // What is kept, and whether the account was there.
        let outcome = Arc::new(Mutex::new((minted.clone(), true)));
        let (account_id, written) = (self.account_id.clone(), outcome.clone());
        let keep = move |current: Value, _| {
            let Some(mut account) = Account::read_of(&current, account_id.as_deref())? else {
                *written.lock() = (minted.clone(), false);
                return Ok(current);
            };
            let entry = merged(&minted, account.access_token(), known.clone());
            account.set("accessToken", entry.to_value());
            *written.lock() = (entry, true);
            Ok(account.into_state())
        };
        let id = &self.upstream_id;
        let saved = self.repo.save_state(id, Box::new(keep)).await;
        let (entry, is_found) = outcome.lock().clone();
        match saved {
            Err(error) if find_error::<UpstreamGoneError>(&error).is_none() => return Err(error),
            Err(_) => tracing::warn!("ensureChatGPTAccessToken: ChatGPT upstream {id} disappeared mid-request"),
            Ok(()) if !is_found => tracing::warn!(
                "ensureChatGPTAccessToken: ChatGPT account {} not found in upstream {id}",
                self.shown_account()
            ),
            Ok(()) => {}
        }
        Ok(entry)
    }
}

struct StoredAccount {
    holder: Holder,
    /// What the first look finds.
    known: Mutex<Option<Account>>,
    plan: Option<Plan>,
}

type AccountState = OAuthAccountState<AccessToken, Account>;

impl StoredAccount {
    fn state(&self, account: Account) -> AccountState {
        let refresh_token = account.refresh_token().map(str::to_owned);
        let access_token = account.access_token();
        let now = self.holder.repo.now_ms();
        let is_renewable = refresh_token.is_some();
        OAuthAccountState {
            active: account.is_active(),
            access_token_usable: access_token
                .as_ref()
                .is_some_and(|token| is_usable(token, is_renewable, now)),
            refresh_token,
            access_token,
            account,
        }
    }
}

impl OAuthAccount for StoredAccount {
    type Token = AccessToken;
    type Account = Account;
    type Minted = AccessToken;

    async fn load(&self) -> Result<AccountState> {
        let known = self.known.lock().take();
        let account = match known {
            Some(account) => account,
            None => self.holder.read().await?.with_context(|| {
                let (id, account) = (&self.holder.upstream_id, self.holder.shown_account());
                format!("ChatGPT account {account} not found in upstream {id}")
            })?,
        };
        Ok(self.state(account))
    }

    async fn load_for_recovery(&self) -> Result<Option<AccountState>> {
        let stored = self.holder.repo.get_by_id(&self.holder.upstream_id).await?;
        let Some((record, _)) = stored else { return Ok(None) };
        let account = Account::read_of(&record.state, self.holder.account_id.as_deref())?;
        Ok(account.map(|account| self.state(account)))
    }

    async fn unrefreshable(&self, state: AccountState, force: bool) -> Result<OAuthTokenResolution<AccessToken>> {
        let problem = AccessOnlyError::of(state.access_token.as_ref(), self.holder.repo.now_ms());
        let problem = problem.filter(|_| !force).unwrap_or(AccessOnlyError::Refused);
        Err(problem.into())
    }

    /// `mintChatGPTAccessToken`. The new refresh token is kept before anything
    /// else can fail, as the old one is spent.
    async fn mint(&self, refresh_token: &str, _: &AccountState) -> Result<AccessToken> {
        let holder = &self.holder;
        let tokens = refresh_access_token(refresh_token, &*holder.fetcher).await?;
        persist_refresh_token(
            &*holder.repo,
            &holder.upstream_id,
            holder.account_id.as_deref(),
            tokens.refresh_token.clone(),
            holder.on_missing,
        )
        .await?;
        let plan = tokens.id_token.as_deref().map(id_token_plan).transpose()?.flatten();
        let now = holder.repo.now_ms();
        let refreshed_at = iso_string(now);
        let plan = plan.map(|kind| Plan {
            kind,
            observed_at: Some(refreshed_at.clone()),
        });
        Ok(AccessToken {
            expires_at: Some(tokens.expires_at(now)),
            token: tokens.access_token,
            refreshed_at,
            plan: plan.or_else(|| self.plan.clone()),
        })
    }

    async fn persist(&self, minted: AccessToken, state: &AccountState) -> Result<AccessToken> {
        let known = state.account.access_token().and_then(|token| token.plan_observation());
        self.holder.persist(minted, known).await
    }

    /// Only `invalid_grant` may mean that another holder spent the token.
    /// <https://github.com/Wei-Shaw/sub2api/blob/85a3b122545a6c914704f716a612aea00c3d7ecd/backend/internal/service/oauth_refresh_api.go#L173-L193>
    fn is_refresh_race(&self, error: &Error) -> bool {
        find_error::<SessionTerminatedError>(error).is_some_and(|error| error.code == "invalid_grant")
    }

    fn on_race_recovered(&self, _: &AccountState) {
        tracing::info!(
            "ChatGPT refresh-race recovered for upstream {} account {}: sibling rotated, using their access token",
            self.holder.upstream_id,
            self.holder.shown_account(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(name: &str, refreshed_at: &str, plan: Option<(&str, Option<&str>)>) -> AccessToken {
        AccessToken {
            token: name.to_owned(),
            expires_at: Some(1.0),
            refreshed_at: refreshed_at.to_owned(),
            plan: plan.map(|(kind, at)| Plan {
                kind: kind.to_owned(),
                observed_at: at.map(str::to_owned),
            }),
        }
    }

    #[test]
    fn keeps_the_newer_token_and_the_newest_plan() {
        let (old, new) = ("2026-01-01T00:00:00.000Z", "2026-01-02T00:00:00.000Z");
        let late = merged(
            &token("late", old, Some(("plus", None))),
            Some(token("kept", new, None)),
            None,
        );
        assert_eq!(late, token("kept", new, Some(("plus", Some(old)))));
        let newest = "2026-01-03T00:00:00.000Z";
        let current = token("kept", old, Some(("pro", Some(newest))));
        let minted = merged(&token("new", new, Some(("free", None))), Some(current), None);
        assert_eq!(minted, token("new", new, Some(("pro", Some(newest)))));
    }

    #[test]
    fn spends_what_cannot_be_replaced_to_the_end() {
        let mut entry = token("t", "2026-01-01T00:00:00.000Z", None);
        entry.expires_at = Some(100_000.0);
        assert!(is_usable(&entry, false, 99_999) && !is_usable(&entry, true, 99_999));
        entry.expires_at = None;
        assert!(is_usable(&entry, false, 0) && !is_usable(&entry, true, 0));
    }
}
