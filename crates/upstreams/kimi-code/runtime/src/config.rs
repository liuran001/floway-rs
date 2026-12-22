//! Port of `upstreams/kimi-code/runtime/src/config.ts` and `fetch.ts`.

use anyhow::{Result, bail};
use floway_http::{BoxFuture, FetchRequest, Fetcher, HttpError, HttpHeaders, HttpResponse};
use floway_json::parse_as_js;
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::record::UpstreamRecord;
use floway_upstream_shared::url::join_base_and_path;
use serde_json::{Value, json};

use crate::KIND;
use crate::validation::{object, refuse, string};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Region {
    China,
    Overseas,
}

/// `KimiCodeUpstreamConfig`.
#[derive(Clone, PartialEq, Eq)]
pub struct KimiCodeUpstreamConfig {
    pub region: Region,
    pub api_key: String,
}

const LABEL: &str = "Malformed kimi-code upstream config";

/// `parseKimiCodeUpstreamConfig`.
pub fn parse_kimi_code_upstream_config(config: &Value) -> Result<KimiCodeUpstreamConfig, ValidationError> {
    let config = object(Some(config), LABEL)?;
    let region = match config.get("region").and_then(Value::as_str) {
        Some("china") => Region::China,
        Some("overseas") => Region::Overseas,
        _ => return refuse(&format!("{LABEL}: region"), "must be china or overseas"),
    };
    Ok(KimiCodeUpstreamConfig {
        region,
        api_key: string(config.get("apiKey"), &format!("{LABEL}: apiKey"))?.to_owned(),
    })
}

/// `assertKimiCodeUpstreamRecord`: the configuration of a record of this kind.
pub fn kimi_code_config(record: &UpstreamRecord) -> Result<KimiCodeUpstreamConfig, ValidationError> {
    if record.kind != KIND {
        return Err(ValidationError(format!(
            "Expected kimi-code upstream record, got {}",
            record.kind
        )));
    }
    parse_kimi_code_upstream_config(&record.config)
}

/// `kimiCodeStateSurvivesConfigChange`. The account belongs to the key; both
/// regions serve the same subscription.
/// <https://www.kimi.com/code/docs/en/kimi-code/models.html>
pub fn state_survives_config_change(previous: &Value, next: &KimiCodeUpstreamConfig) -> Result<bool, ValidationError> {
    Ok(parse_kimi_code_upstream_config(previous)?.api_key == next.api_key)
}

impl Region {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::China => "china",
            Self::Overseas => "overseas",
        }
    }
}

impl KimiCodeUpstreamConfig {
    /// The configuration as it is stored.
    pub fn to_config(&self) -> Value {
        json!({ "region": self.region.as_str(), "apiKey": self.api_key })
    }

    /// `kimiCodeUrl`. The keys of coding subscriptions are for the coding
    /// service of a region, apart from those of the Moonshot Open Platform and
    /// their billing.
    /// <https://www.kimi.com/code/docs/en/kimi-code/models.html>
    pub fn url(&self, path: &str) -> String {
        let base = match self.region {
            Region::China => "https://api.kimi.com/coding/v1",
            Region::Overseas => "https://api.kimi.ai/coding/v1",
        };
        join_base_and_path(base, path)
    }

    /// `kimiCodeFetch`, a GET.
    pub fn get<'f>(
        &self,
        path: &str,
        accept: Option<&str>,
        fetcher: &'f dyn Fetcher,
    ) -> BoxFuture<'f, Result<HttpResponse, HttpError>> {
        let mut headers = HttpHeaders::new();
        headers.set_secret("authorization", format!("Bearer {}", self.api_key));
        if let Some(accept) = accept {
            headers.set("accept", accept);
        }
        fetcher.fetch(FetchRequest {
            url: self.url(path),
            method: "GET".to_owned(),
            headers: headers.to_request(),
            body: None,
        })
    }

    /// What an endpoint tells of the account, by `readKimiCodeJson`.
    pub async fn ask(&self, path: &str, fetcher: &dyn Fetcher) -> Result<Value> {
        let response = self.get(path, Some("application/json"), fetcher).await?;
        let status = response.status;
        let text = response.body.text().await?;
        if !(200..300).contains(&status) {
            bail!("Kimi Code {path} returned {status}: {text}");
        }
        Ok(parse_as_js(&text)?)
    }
}
