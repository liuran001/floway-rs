//! Asks ChatGPT for the quota of an account, whether or not it is used. Port of
//! `upstreams/chatgpt/runtime/src/usage-probe.ts`.

use anyhow::{Result, bail};
use floway_http::{FetchRequest, Fetcher, HttpHeaders};
use floway_json::parse_as_js;

use crate::auth::oauth::snippet;
use crate::constants::{BACKEND_BASE, USAGE_PATH, USER_AGENT};
use crate::quota::{Snapshot, read_usage};

/// A reading for every limit of the account.
pub async fn fetch_usage(
    access_token: &str,
    account_id: Option<&str>,
    fetcher: &dyn Fetcher,
    now: impl Fn() -> i64,
) -> Result<Vec<Snapshot>> {
    let mut headers = HttpHeaders::new();
    headers.set_secret("authorization", format!("Bearer {access_token}"));
    if let Some(account_id) = account_id {
        headers.set("chatgpt-account-id", account_id);
    }
    headers.set("user-agent", USER_AGENT);
    headers.set("accept", "application/json");
    let request = FetchRequest {
        url: format!("{BACKEND_BASE}{USAGE_PATH}"),
        method: "GET".to_owned(),
        headers: headers.to_request(),
        body: None,
    };
    let response = fetcher.fetch(request).await?;
    let status = response.status;
    let body = response.body.text().await?;
    if !(200..300).contains(&status) {
        bail!("ChatGPT usage returned {status}: {}", snippet(&body));
    }
    read_usage(&parse_as_js(&body)?, now())
}
