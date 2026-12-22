//! Refreshes are shared, survive their clients and recover from races.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Error, Result, anyhow};
use floway_http::HttpHeaders;
use floway_protocols::common::BufferedHttpBody;
use floway_upstream_runtime::oauth::{
    OAuthAccount, OAuthAccountState, OAuthFlights, OAuthRefreshTimeoutError, OAuthTokenRateLimitError,
    OAuthTokenResolution, find_error, resolve_oauth_access_token,
};

fn limited() -> OAuthTokenRateLimitError {
    OAuthTokenRateLimitError::new("slow down", HttpHeaders::new(), Some("7"), BufferedHttpBody::None)
}

#[tokio::test]
async fn requests_share_a_refresh_and_its_error() {
    let flights = Arc::new(OAuthFlights::<u32>::default());
    let runs = Arc::new(AtomicUsize::new(0));
    let refresh = || {
        let runs = runs.clone();
        flights.run("k".into(), async move {
            runs.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            Err(Error::new(limited()).context("refreshing"))
        })
    };
    let (one, two) = tokio::join!(refresh(), refresh());
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    for error in [one.unwrap_err(), two.unwrap_err()] {
        assert_eq!(error.to_string(), "refreshing");
        assert_eq!(
            find_error::<OAuthTokenRateLimitError>(&error).unwrap().retry_after(),
            Some("7")
        );
    }
    // The next one starts over.
    refresh().await.unwrap_err();
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_refresh_outlives_the_request_that_started_it() {
    let flights = Arc::new(OAuthFlights::<u32>::default());
    let (stored, was_stored) = tokio::sync::oneshot::channel();
    let (go, gone) = tokio::sync::oneshot::channel::<()>();
    {
        let refresh = flights.run("k".into(), async move {
            gone.await?;
            stored.send(()).unwrap();
            Ok(1)
        });
        let refresh = std::pin::pin!(refresh);
        assert!(futures_util::poll!(refresh).is_pending());
    }
    go.send(()).unwrap();
    was_stored.await.unwrap();
}

#[tokio::test]
async fn a_panicking_refresh_fails_and_leaves_nothing_behind() {
    let flights = Arc::new(OAuthFlights::<u32>::default());
    flights.run("k".into(), async { panic!("bug") }).await.unwrap_err();
    assert_eq!(flights.run("k".into(), async { Ok(2) }).await.unwrap(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_hung_refresh_times_out() {
    let flights = Arc::new(OAuthFlights::<u32>::default());
    let error = flights.run("k".into(), std::future::pending()).await.unwrap_err();
    assert_eq!(error.to_string(), "OAuth token refresh timed out after 15000ms");
    let timeout = find_error::<OAuthRefreshTimeoutError>(&error).unwrap();
    assert_eq!(timeout.0, Duration::from_secs(15));
}

type State = OAuthAccountState<&'static str, ()>;

fn state(refresh: Option<&str>, access: Option<&'static str>, usable: bool) -> State {
    OAuthAccountState {
        account: (),
        active: true,
        refresh_token: refresh.map(str::to_owned),
        access_token: access,
        access_token_usable: usable,
    }
}

/// Loads its states in order, the last one again and again. Minting fails for
/// the refresh token `spent`.
#[derive(Clone)]
struct Account {
    states: Arc<Mutex<Vec<State>>>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Account {
    fn new(states: &[State]) -> Self {
        Self {
            states: Arc::new(Mutex::new(states.to_vec())),
            log: Arc::default(),
        }
    }

    fn note(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }

    async fn resolve(&self, force: bool) -> Result<OAuthTokenResolution<&'static str>> {
        resolve_oauth_access_token(&Arc::default(), "k", force, self.clone()).await
    }

    fn log(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap())
    }
}

impl OAuthAccount for Account {
    type Token = &'static str;
    type Account = ();
    type Minted = &'static str;

    async fn load(&self) -> Result<State> {
        let mut states = self.states.lock().unwrap();
        Ok(if states.len() > 1 {
            states.remove(0)
        } else {
            states[0].clone()
        })
    }

    async fn unrefreshable(&self, _: State, force: bool) -> Result<OAuthTokenResolution<&'static str>> {
        Err(anyhow!("unrefreshable {force}"))
    }

    async fn mint(&self, refresh_token: &str, _: &State) -> Result<&'static str> {
        self.note(format!("mint {refresh_token}"));
        if refresh_token == "spent" {
            Err(anyhow!("invalid_grant"))
        } else {
            Ok("minted")
        }
    }

    async fn persist(&self, minted: &'static str, _: &State) -> Result<&'static str> {
        self.note(format!("persist {minted}"));
        Ok(minted)
    }

    fn is_refresh_race(&self, error: &Error) -> bool {
        error.to_string() == "invalid_grant"
    }

    fn on_race_recovered(&self, _: &State) {
        self.note("recovered".into());
    }

    async fn on_refresh_error(&self, error: &Error, _: &State) -> Result<()> {
        self.note(format!("error {error}"));
        Ok(())
    }
}

fn resolved(entry: &'static str, freshly_minted: bool) -> OAuthTokenResolution<&'static str> {
    OAuthTokenResolution { entry, freshly_minted }
}

#[tokio::test]
async fn tokens_are_minted_when_needed() {
    let account = Account::new(&[state(Some("r"), Some("a"), true)]);
    assert_eq!(account.resolve(false).await.unwrap(), resolved("a", false));
    assert!(account.log().is_empty());
    assert_eq!(account.resolve(true).await.unwrap(), resolved("minted", true));
    assert_eq!(account.log(), ["mint r", "persist minted"]);

    let stale = Account::new(&[state(Some("r"), Some("a"), false)]);
    assert_eq!(stale.resolve(false).await.unwrap(), resolved("minted", true));

    let fixed = Account::new(&[state(None, Some("a"), true)]);
    assert_eq!(fixed.resolve(true).await.unwrap_err().to_string(), "unrefreshable true");
}

#[tokio::test]
async fn a_lost_race_takes_the_winners_token() {
    let spent = state(Some("spent"), None, false);
    let won = Account::new(&[spent.clone(), state(Some("r"), Some("won"), true)]);
    assert_eq!(won.resolve(true).await.unwrap(), resolved("won", false));
    assert_eq!(won.log(), ["mint spent", "recovered"]);

    // The winner's token is no longer usable: its refresh token is.
    let again = Account::new(&[spent.clone(), state(Some("r"), Some("old"), false)]);
    assert_eq!(again.resolve(false).await.unwrap(), resolved("minted", true));
    assert_eq!(again.log(), ["mint spent", "recovered", "mint r", "persist minted"]);

    // Nobody else refreshed, so the grant is really gone.
    let lost = Account::new(std::slice::from_ref(&spent));
    assert_eq!(lost.resolve(false).await.unwrap_err().to_string(), "invalid_grant");
    assert_eq!(lost.log(), ["mint spent", "error invalid_grant"]);

    // An account that was switched off meanwhile is not used.
    let inactive = Account::new(&[
        spent,
        OAuthAccountState {
            active: false,
            ..state(Some("r"), Some("a"), true)
        },
    ]);
    inactive.resolve(false).await.unwrap_err();
    assert_eq!(inactive.log(), ["mint spent", "error invalid_grant"]);
}
